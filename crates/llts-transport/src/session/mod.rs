//! Tying the socket, the handshakes, the packet ciphers and the sans-I/O sessions together.

mod backup;
mod connection;
mod driver;
mod event;
mod framing;
mod handshaking;
mod source_pins;

pub use driver::{Driver, DriverConfig};
pub use event::DriverEvent;
