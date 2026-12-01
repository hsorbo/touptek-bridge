#[cfg(not(target_os = "linux"))]
compile_error!("touptek-mcp requires Linux V4L2");

pub mod backend;
pub mod capture;
pub mod controls;
pub mod discovery;
pub mod http;
mod native;
pub mod protocol;
pub mod server;
