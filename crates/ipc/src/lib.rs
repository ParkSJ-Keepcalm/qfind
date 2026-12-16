//! Framing and local service IPC.
//!
//! Pipe writes are synchronous and can block indefinitely. The service must use
//! a dedicated writer thread and bounded queue for each client. On queue overflow
//! it must disconnect/resynchronize that client, never block the event producer.
//! The interactive-user ACL permits any interactive session to connect; callers
//! must enforce their own session, identity and data-visibility policy.

pub mod frame;
#[cfg(windows)]
pub mod pipe;
