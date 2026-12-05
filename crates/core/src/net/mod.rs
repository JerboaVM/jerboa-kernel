//! The network: what travels on the wire and the machines that speak it.
//!
//! No sockets and no devices here: bytes in, bytes out, and time as a
//! number. The kernel adds the rest.

pub mod tcp;
pub mod wire;
