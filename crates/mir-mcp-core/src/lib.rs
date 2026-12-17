//! Model Context Protocol tools for MIR projects.
//!
//! [`tools`] is the catalog and executor: a small set of generic tools that read
//! the project document, patch entities and apply the same edit transactions the
//! editor uses. [`permission`] names the actions that stay off until the user
//! turns them on. [`server`] speaks MCP over newline-delimited JSON-RPC and asks
//! the user through elicitation when a call needs a permission that is off.
//! [`headless`] runs the tools on a project folder without an editor, a window or
//! a GPU device.
#![forbid(unsafe_code)]
pub mod debug;
pub mod headless;
pub mod permission;
mod schema;
pub mod server;
pub mod tools;

pub use permission::Permission;
