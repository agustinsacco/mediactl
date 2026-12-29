//! Shared by all integration tests. Each test program uses only a part of it.
#![allow(dead_code, unused_imports)]

pub mod apps;
pub mod home;
pub mod library;
pub mod logs;
pub mod plex;
pub mod run;
pub mod server;
pub mod settings;
pub mod spaced;
pub mod tdarr;

pub use home::{Home, service_config};
pub use run::{Clock, Input, Run, feed};
pub use server::{CLOSED_ADDRESS, FakeApp, Reply, Seen};
