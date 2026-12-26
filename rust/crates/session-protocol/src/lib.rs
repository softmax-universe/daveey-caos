//! The chat v3 protocol: naming, records, transitions and validation shared
//! by the host client and the workers so every process accepts exactly the
//! same session history (design/chat.md).

// A new variant of a closed enum must be handled where it is matched
// (ENGINEERING.md, "Enforcement layers"). These lints do not reach every match;
// see "Gaps" there.
#![deny(
    clippy::wildcard_enum_match_arm,
    clippy::match_wildcard_for_single_variants
)]

pub mod v3;
