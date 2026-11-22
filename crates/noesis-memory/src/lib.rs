//! Place-indexed memory (build item 2, inspiration 4.1-4.3): which places a
//! tool call walks into, which memories are attached there, whether a
//! memory still holds, and which ones to surface. Pure rules shared by
//! noesisd and the eval; no IO.

pub mod diff;
pub mod digest;
pub mod place;
pub mod proposal;
pub mod repo;
pub mod report;
pub mod reshape;
pub mod surface;
pub mod verifier;
