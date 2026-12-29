//! What every command shares. Nothing in here knows a command.

pub mod app;
pub mod child;
pub mod config;
pub mod config_edit;
pub mod error;
pub mod files;
pub mod http;
pub mod interrupt;
pub mod output;
pub mod owned_directory;
pub mod pattern;
pub mod redact;
pub mod runtime;
pub mod secret;
pub mod time;
