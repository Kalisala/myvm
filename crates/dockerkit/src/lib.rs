//! Portable Docker Engine code for MyVM: the engine's HTTP API, the curated app catalogue and the
//! Docker Hub client. Nothing here touches Windows, so a Linux binary can reuse it.

pub mod api;
pub mod hub;
pub mod templates;
pub mod tar;
