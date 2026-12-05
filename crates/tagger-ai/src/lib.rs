//! Assistant layer for the Tagger rewrite.
//!
//! The model can read the library and propose changes through tools, but it can
//! never write. Every edit it suggests goes into a pending `tagger-core` changeset,
//! and a person applies it. Tag values, file names and remote metadata are treated as
//! untrusted data, never as instructions.
