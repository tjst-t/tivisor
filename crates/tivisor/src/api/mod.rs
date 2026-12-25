//! The socket of the VMM, with which one VM is managed without a daemon. The rules are in
//! `docs/spec/02-management-api/02-vmm-socket.md`.
//!
//! Each connection sends requests in the format of [Varlink](https://varlink.org). One thread,
//! `api`, accepts the connections, reads the requests and sends the replies. It never waits for
//! a client, and may only make a few system calls. Whoever may connect may do everything with
//! this VM. The limits in this module keep a client with a defect from disturbing the VM and the
//! other clients.
//!
//! - [`socket`]: the file of the socket
//! - [`server`]: the thread, and which connection is next
//! - [`connection`]: the bytes of one connection, and when it is closed
//! - [`request`]: what a request means, and the reply to it
//! - [`descriptors`]: receives descriptors, and closes them on a thread of their own
//! - [`rate`]: how many requests are allowed in a time

mod connection;
mod descriptors;
mod rate;
mod request;
mod server;
mod socket;

#[cfg(test)]
mod tests;

pub use server::Server;
pub(crate) use server::add_calls;
pub use socket::{MAX_PATH, SocketFile, create_socket};
