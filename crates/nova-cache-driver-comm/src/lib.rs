//! # Nova Cache Driver Communication
//!
//! Communication layer between the user-mode cache service and the kernel
//! minifilter driver. Uses `FilterConnectCommunicationPort` for bidirectional
//! message passing and a shared-memory ring buffer for high-throughput I/O.
//!
//! ## Modules
//!
//! - [`port`]: Filter communication port management (connect, send, receive).
//! - [`messages`]: Shared message structures between user-mode and kernel.
//! - [`shared_mem`]: Shared-memory ring buffer and L1/L2 cache directories.

pub mod messages;
pub mod port;
pub mod shared_mem;
