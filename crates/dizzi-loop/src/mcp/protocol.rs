//! The MCP wire rules, pure: request envelopes for both protocol eras,
//! reading the `server/discover` probe, tool names and definitions as the
//! model sees them, and tool results as text.
//!
//! Two eras: 2026-07-28 is stateless (no handshake; every request carries
//! its version and capabilities in `_meta`); 2025-11-25 and earlier start
//! with `initialize`. dizzi probes `server/discover` first and falls back to
//! `initialize` when the probe fails in a way a current server would not.

use base64::Engine;
use serde_json::{json, Value};

pub const MODERN: &str = "2026-07-28";
/// The newest handshake-era version, offered in `initialize`.
pub const LEGACY: &str = "2025-11-25";
/// Versions dizzi accepts from `initialize`.
pub const LEGACY_VERSIONS: [&str; 4] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];
/// Longest tool description the model is sent; Claude Code cuts at the same.
pub const MAX_DESCRIPTION: usize = 2048;
/// Longest tool name the providers take (OpenAI's limit; Anthropic's is 128).
pub const MAX_TOOL_NAME: usize = 64;

/// The protocol a connection speaks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Era {
    Modern,
    /// The version `initialize` agreed on.
    Legacy(String),
}

impl Era {
    pub fn version(&self) -> &str {
        match self {
            Era::Modern => MODERN,
            Era::Legacy(v) => v,
        }
    }
}

pub fn client_info() -> Value {
    json!({"name": "dizzi", "version": env!("CARGO_PKG_VERSION")})
}

/// A request. In the current era its `_meta` carries the version, the
/// client's capabilities (none: no sampling, roots or elicitation) and who
/// it is.
pub fn request(id: u64, method: &str, params: Value, era: &Era) -> Value {
    let mut params = if params.is_object() {
        params
    } else {
        json!({})
    };
    if *era == Era::Modern {
        params["_meta"] = json!({
            "io.modelcontextprotocol/protocolVersion": MODERN,
            "io.modelcontextprotocol/clientCapabilities": {},
            "io.modelcontextprotocol/clientInfo": client_info(),
        });
    }
    json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})
}

pub fn notification(method: &str, params: Value) -> Value {
    json!({"jsonrpc": "2.0", "method": method, "params": params})
}

pub fn initialize_params() -> Value {
    json!({"protocolVersion": LEGACY, "capabilities": {}, "clientInfo": client_info()})
}

/// What `initialize`'s result agreed on: a version dizzi speaks, or why not.
pub fn initialized(result: &Value) -> Result<Era, String> {
    let v = result["protocolVersion"].as_str().unwrap_or_default();
    if LEGACY_VERSIONS.contains(&v) {
        Ok(Era::Legacy(v.to_string()))
    } else {
        Err(format!("the server answered initialize with protocol version {v:?}, which dizzi does not speak"))
    }
}

/// A JSON-RPC error a current-era server sends when the probe itself was
/// fine but something about it was not: an unsupported version, or headers
/// that do not match the body. Those mean "modern", not "legacy".
pub fn modern_error(code: i64) -> bool {
    matches!(code, -32022..=-32020)
}

/// What the `server/discover` probe showed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Probe {
    Modern,
    /// Fall back to `initialize`.
    Legacy,
    Fail(String),
}

/// Reads a `server/discover` result: current if it lists 2026-07-28.
pub fn discovered(result: &Value) -> Probe {
    let versions: Vec<&str> = result["supportedVersions"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    if versions.contains(&MODERN) {
        Probe::Modern
    } else if versions.iter().any(|v| LEGACY_VERSIONS.contains(v)) {
        Probe::Legacy
    } else {
        Probe::Fail(format!(
            "the server speaks protocol versions {versions:?}, none of which dizzi does"
        ))
    }
}

/// A tool as the server lists it.
#[derive(Debug, Clone, PartialEq)]
pub struct Listed {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
}

/// One page of `tools/list`: its tools and the next cursor.
pub fn tools_page(result: &Value) -> Result<(Vec<Listed>, Option<String>), String> {
    let tools = result["tools"]
        .as_array()
        .ok_or("tools/list answered without a tools list")?;
    let mut out = Vec::new();
    for t in tools {
        let name = t["name"]
            .as_str()
            .filter(|n| !n.is_empty())
            .ok_or("tools/list has a tool without a name")?;
        let description = t["description"]
            .as_str()
            .or_else(|| t["title"].as_str())
            .unwrap_or_default()
            .to_string();
        let mut schema = t["inputSchema"].clone();
        if !schema.is_object() {
            schema = json!({"type": "object", "properties": {}});
        }
        if schema.get("type").is_none() {
            schema["type"] = json!("object");
        }
        out.push(Listed {
            name: name.to_string(),
            description,
            input_schema: schema,
        });
    }
    let next = result["nextCursor"]
        .as_str()
        .filter(|c| !c.is_empty())
        .map(str::to_string);
    Ok((out, next))
}

/// The name the model calls a tool by, as Claude Code names it:
/// `mcp__<server>__<tool>`, other characters as `_`, cut to fit.
pub fn exposed_name(server: &str, tool: &str) -> String {
    let clean: String = tool
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    format!("mcp__{server}__{clean}")
        .chars()
        .take(MAX_TOOL_NAME)
        .collect()
}

/// The definition sent to the model. Not `strict`: MCP schemas are
/// arbitrary JSON Schema, which strict mode refuses.
pub fn definition(exposed: &str, server: &str, t: &Listed) -> Value {
    let mut d = t.description.clone();
    if d.chars().count() > MAX_DESCRIPTION {
        d = d.chars().take(MAX_DESCRIPTION).collect::<String>() + " [description cut]";
    }
    let d = if d.trim().is_empty() {
        format!("{} (MCP server {server})", t.name)
    } else {
        format!("{d}\n\n(MCP server {server}, tool {})", t.name)
    };
    json!({"name": exposed, "description": d, "input_schema": t.input_schema})
}

/// A `tools/call` result as text for the model, and whether it failed.
/// Content the loop cannot show (images, audio, binary resources) is named,
/// never dropped silently. A current-era result asking for more input
/// (`input_required`) is a failure: dizzi has no way to give it.
pub fn render_result(result: &Value) -> (String, bool) {
    if result["resultType"] == "input_required" {
        return (
            "the server asked for more input (a multi round-trip request), which dizzi cannot give yet".into(),
            true,
        );
    }
    let mut parts = Vec::new();
    for c in result["content"].as_array().into_iter().flatten() {
        let mime = c["mimeType"].as_str().unwrap_or("unknown type");
        let size = |k: &str| c[k].as_str().map_or(0, |d| d.len() * 3 / 4);
        parts.push(match c["type"].as_str().unwrap_or_default() {
            "text" => c["text"].as_str().unwrap_or_default().to_string(),
            "image" => format!(
                "[an image ({mime}, ~{} bytes); dizzi cannot show images yet]",
                size("data")
            ),
            "audio" => format!(
                "[audio ({mime}, ~{} bytes); dizzi cannot play audio]",
                size("data")
            ),
            "resource" => {
                let r = &c["resource"];
                match r["text"].as_str() {
                    Some(t) => format!("[resource {}]\n{t}", r["uri"].as_str().unwrap_or_default()),
                    None => format!(
                        "[a binary resource {} ({}); not shown]",
                        r["uri"].as_str().unwrap_or_default(),
                        r["mimeType"].as_str().unwrap_or("unknown type")
                    ),
                }
            }
            "resource_link" => format!(
                "[resource link: {} {}]",
                c["name"].as_str().unwrap_or_default(),
                c["uri"].as_str().unwrap_or_default()
            ),
            other => format!("[content of type {other:?}; not shown]"),
        });
    }
    if parts.is_empty() {
        if let Some(s) = result.get("structuredContent").filter(|s| !s.is_null()) {
            parts.push(serde_json::to_string_pretty(s).unwrap_or_default());
        }
    }
    let is_error = result["isError"] == true;
    let text = parts.join("\n");
    let text = if text.trim().is_empty() {
        if is_error {
            "[the tool failed and said nothing]"
        } else {
            "[no output]"
        }
        .to_string()
    } else {
        text
    };
    (text, is_error)
}

/// A header value as sent: plain if it is safe ASCII, else the spec's
/// Base64 sentinel (`=?base64?...?=`).
pub fn header_value(s: &str) -> String {
    let safe = !s.is_empty()
        && s.trim() == s
        && s.chars()
            .all(|c| c == ' ' || c == '\t' || ('!'..='~').contains(&c));
    if safe {
        s.to_string()
    } else {
        format!(
            "=?base64?{}?=",
            base64::engine::general_purpose::STANDARD.encode(s.as_bytes())
        )
    }
}

/// `Mcp-Param-<Name>` headers for arguments the tool's schema marks with
/// `x-mcp-header` (current era).
pub fn param_headers(schema: &Value, args: &Value) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for (k, p) in schema["properties"].as_object().into_iter().flatten() {
        let (Some(h), Some(v)) = (p["x-mcp-header"].as_str(), args.get(k)) else {
            continue;
        };
        let v = match v {
            Value::String(s) => s.clone(),
            Value::Null => continue,
            other => other.to_string(),
        };
        out.push((format!("Mcp-Param-{h}"), header_value(&v)));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modern_requests_carry_their_version_and_legacy_ones_do_not() {
        let m = request(3, "tools/list", json!({"cursor": "c"}), &Era::Modern);
        assert_eq!(m["params"]["cursor"], "c");
        assert_eq!(
            m["params"]["_meta"]["io.modelcontextprotocol/protocolVersion"],
            MODERN
        );
        let l = request(3, "tools/list", Value::Null, &Era::Legacy(LEGACY.into()));
        assert_eq!(l["params"], json!({}));
        assert_eq!(l["id"], 3);
    }

    #[test]
    fn the_probe_and_the_handshake_pick_an_era() {
        assert_eq!(
            discovered(&json!({"supportedVersions": ["2026-07-28", "2025-11-25"]})),
            Probe::Modern
        );
        assert_eq!(
            discovered(&json!({"supportedVersions": ["2025-06-18"]})),
            Probe::Legacy
        );
        assert!(matches!(
            discovered(&json!({"supportedVersions": ["1999-01-01"]})),
            Probe::Fail(_)
        ));
        assert_eq!(
            initialized(&json!({"protocolVersion": "2025-06-18"})),
            Ok(Era::Legacy("2025-06-18".into()))
        );
        assert!(initialized(&json!({"protocolVersion": "2030-01-01"})).is_err());
        assert!(modern_error(-32022) && !modern_error(-32601));
    }

    #[test]
    fn tools_are_named_as_claude_code_names_them_and_fit_every_provider() {
        assert_eq!(exposed_name("docs", "search.v2"), "mcp__docs__search_v2");
        assert_eq!(exposed_name("s", &"x".repeat(100)).len(), MAX_TOOL_NAME);
        let (tools, next) = tools_page(&json!({"tools": [
            {"name": "a", "description": "does a", "inputSchema": {"properties": {}}},
            {"name": "b", "title": "B tool"}
        ], "nextCursor": "p2"}))
        .unwrap();
        assert_eq!(next.as_deref(), Some("p2"));
        assert_eq!(tools[0].input_schema["type"], "object");
        assert_eq!(tools[1].description, "B tool");
        let d = definition("mcp__s__a", "s", &tools[0]);
        assert!(d.get("strict").is_none());
        assert!(d["description"]
            .as_str()
            .unwrap()
            .ends_with("(MCP server s, tool a)"));
        assert!(tools_page(&json!({"tools": [{"description": "nameless"}]})).is_err());
    }

    #[test]
    fn results_become_text_and_nothing_is_dropped_silently() {
        let (t, e) = render_result(&json!({"content": [
            {"type": "text", "text": "hello"},
            {"type": "image", "data": "aGVsbG8=", "mimeType": "image/png"},
            {"type": "resource", "resource": {"uri": "file:///a", "text": "body"}},
            {"type": "resource_link", "uri": "file:///b", "name": "b"}
        ]}));
        assert!(!e);
        assert!(t.starts_with("hello\n[an image (image/png"), "{t}");
        assert!(
            t.contains("[resource file:///a]\nbody") && t.contains("resource link: b file:///b")
        );
        let (s, _) = render_result(&json!({"content": [], "structuredContent": {"n": 1}}));
        assert!(s.contains("\"n\": 1"));
        assert!(render_result(&json!({"isError": true, "content": []})).1);
        assert!(render_result(&json!({"resultType": "input_required"})).1);
    }

    #[test]
    fn unsafe_header_values_use_the_base64_sentinel() {
        assert_eq!(header_value("get_weather"), "get_weather");
        assert_eq!(
            header_value("Hello, 世界"),
            "=?base64?SGVsbG8sIOS4lueVjA==?="
        );
        assert_eq!(header_value(" padded"), "=?base64?IHBhZGRlZA==?=");
        let schema = json!({"properties": {"region": {"type": "string", "x-mcp-header": "Region"}, "q": {}}});
        assert_eq!(
            param_headers(&schema, &json!({"region": "us-west1", "q": "x"})),
            vec![("Mcp-Param-Region".to_string(), "us-west1".to_string())]
        );
    }
}
