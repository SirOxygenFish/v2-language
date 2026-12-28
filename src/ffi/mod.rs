//! Native FFI: C declarations, types, libraries and calls (INTERNALS ch. 16).

#[allow(unsafe_code)] // Calls native code.
pub mod call;
#[allow(unsafe_code)] // Is called by it.
pub mod callback;
pub mod cdecl;
#[allow(unsafe_code)] // A signal handler, and what the kernel gives it.
pub mod crash;
pub mod exec;
pub mod header;
pub mod lib;
#[allow(unsafe_code)] // Reads and writes C's values where they are.
pub mod mem;
pub mod types;
