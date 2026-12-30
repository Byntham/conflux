#![allow(clippy::disallowed_methods)]

pub mod access;
pub mod accounts;
pub mod activity;
pub mod analytics;
pub mod api;
pub mod app;
pub mod backup;
pub mod cli;
pub mod config;
pub mod dashboard;
pub mod fsutil;
pub mod guests;
pub mod hubmove;
pub mod hubstate;
pub mod keeprolling;
pub mod lifecycle;
pub mod link;
pub mod machines;
pub mod management;
pub mod node;
pub mod oauth;
pub mod pricing;
pub mod proxy;
pub mod refresh;
pub mod requests;
pub mod router;
pub mod service;
pub mod setup;
pub mod supervisor;
pub mod tailnet;
#[cfg(windows)]
pub mod tray;
pub mod update;
pub mod usage;
pub mod ws;
