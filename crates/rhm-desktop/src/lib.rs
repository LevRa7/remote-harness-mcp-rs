//! Native Windows Desktop GUI & System Tray application for Remote Harness MCP.
//!
//! Core configuration, state snapshots, QR SVG generation, IPC command parsing,
//! and lifecycle control are cross-platform so `cargo test --workspace` and
//! `cargo clippy --workspace --all-targets` pass cleanly on every OS.

pub mod config;
pub mod controller;
pub mod icon;
pub mod ipc;
pub mod logging;
pub mod qr;
pub mod state;
