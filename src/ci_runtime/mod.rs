//! Runtime contracts for generated CI, independent of rendering and review policy.
pub mod cancellation;
pub mod cli;
pub mod dependencies;
pub mod group;
pub mod observer;
pub mod process;
pub mod report_adapters;
pub mod report_contract;
pub mod report_exec;
pub mod report_reconcile;
pub mod report_runner;
mod trusted_platform;
