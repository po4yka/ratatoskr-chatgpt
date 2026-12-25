//! The private broker of the tests starts although another socket took its port first.

#![allow(
    clippy::expect_used,
    clippy::panic,
    reason = "test failures report through panics"
)]

#[path = "common/broker.rs"]
#[allow(
    dead_code,
    reason = "the shared private-broker helper offers more than this test uses"
)]
mod broker;

use std::net::{TcpListener, TcpStream};

use broker::{PrivateBroker, free_port};

/// The system gives a port that the helper chose to somebody else before the server binds it: to a
/// listener, or to the near end of a connection.
#[test]
fn a_taken_port_makes_the_broker_start_on_others() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).expect("a listener");
    let listening = listener.local_addr().expect("an address");
    let connection = TcpStream::connect(listening).expect("a connection");
    let connected = connection.local_addr().expect("an address");

    let mut taken = vec![
        (connected.port(), free_port()),
        (free_port(), listening.port()),
        (listening.port(), free_port()),
    ];
    let broker = PrivateBroker::start_on(false, || {
        taken.pop().unwrap_or_else(|| (free_port(), free_port()))
    });

    assert!(taken.is_empty(), "every taken port was tried");
    assert_eq!(broker.total_connections(), 0, "the server itself answers");
}
