//! The socket of the VMM, with which one VM is managed without a daemon. The rules are in
//! `docs/spec/02-management-api/02-vmm-socket.md`.
//!
//! Each connection sends requests in the format of [Varlink](https://varlink.org). One thread,
//! `api`, accepts the connections, reads the requests and sends the replies. It never waits for
//! a client, and may only make a few system calls. Two others, `api-control` and `api-operation`,
//! ask the VM, and `console` passes on the input for its serial port.
//! Whoever may connect may do everything with this VM. The limits in this module keep a client with
//! a defect from disturbing the VM and the other clients.
//!
//! - `socket`: the file of the socket
//! - `server`: the thread, and which connection is next
//! - `connection`: the bytes of one connection, and when it is closed
//! - `request`: what a request means, and the reply to it
//! - `control`: the threads that ask the VM
//! - `operation`: which operations the state of the VM allows
//! - `records`: the requests that a client can repeat
//! - `jobs`: what goes on after the reply
//! - `device_jobs`: those that add or remove a device
//! - `save`: the files and the result of a save
//! - `status`: what the VM is doing, and how that is written
//! - `events`: what has happened to the VM, for those that subscribe to it
//! - `console`: the serial port, and the thread for its input
//! - `stream`: the socket of one connection, with the descriptors that come with the data
//! - `descriptors`: closes the files of clients on a thread of their own
//! - [`client`]: the other side, for the commands of `tivisor`
//! - `rate`: how many requests are allowed in a time

pub mod client;
mod connection;
mod console;
pub(crate) mod control;
mod descriptors;
#[cfg_attr(not(test), expect(dead_code, reason = "#385 begins these jobs"))]
mod device_jobs;
mod events;
mod jobs;
mod operation;
mod rate;
mod records;
mod request;
mod save;
mod server;
mod socket;
mod status;
mod stream;

#[cfg(test)]
mod tests;

pub use console::Console;
pub use control::END_SIGNAL;
pub use events::{EndReason, Events, warning_text};
pub use jobs::Jobs;
pub(crate) use server::add_calls;
pub use server::{Replies, Server};
pub use socket::{MAX_PATH, SocketFile, create_socket, inherited_socket};
pub use status::{Operator, Status, Vm, new_instance};
