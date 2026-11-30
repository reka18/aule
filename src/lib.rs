//! aulë: keeps a fixed number of self-hosted GitHub Actions runners ready on
//! machines you own. See `SPEC.md` for the design.

pub mod config;
pub mod daemon;
pub mod doctor;
pub mod github;
pub mod init;
pub mod ipc;
pub mod lfs;
pub mod runner;
pub mod secret;
pub mod service;
pub mod slot;
pub mod supervisor;
