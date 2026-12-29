//! Service lifecycle and policy runtime integration tests.

#[path = "clipboard_lifecycle.rs"]
mod clipboard_lifecycle;
#[path = "file_transfer_lifecycle.rs"]
mod file_transfer_lifecycle;
#[path = "forwarding_lifecycle.rs"]
mod forwarding_lifecycle;
#[path = "service_policy_runtime.rs"]
mod service_policy_runtime;
#[path = "terminal_lifecycle.rs"]
mod terminal_lifecycle;
#[path = "web_lifecycle.rs"]
mod web_lifecycle;
#[path = "web_proxy.rs"]
mod web_proxy;
