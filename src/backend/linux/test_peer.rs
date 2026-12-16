//! Directly connected D-Bus peers for tests. A client talks to a server that
//! stands in for a desktop service such as the portal, with no bus in between.

use std::future::Future;
use std::os::unix::net::UnixStream;
use std::time::Duration;

use async_io::Timer;
use futures_lite::future::{block_on, or, zip};
use zbus::connection::Builder;
use zbus::{Connection, Guid};

/// Runs a test that talks to a stand-in service. A service that never answers
/// fails the test instead of hanging it.
pub fn run<T>(test: impl Future<Output = T>) -> T {
    block_on(or(async { Some(test.await) }, async {
        Timer::after(Duration::from_secs(20)).await;
        None
    }))
    .expect("the test did not finish within 20 s")
}

/// A client connected straight to a server that offers whatever `serve` adds.
/// The server answers a call only if it serves at least one object.
pub async fn serving(
    serve: impl FnOnce(Builder<'static>) -> zbus::Result<Builder<'static>>,
) -> (Connection, Connection) {
    let (server_end, client_end) = UnixStream::pair().unwrap();
    let server = serve(
        Builder::async_io_unix_stream(server_end)
            .server(Guid::generate())
            .unwrap()
            .p2p(),
    )
    .unwrap()
    .build();
    let client = Builder::async_io_unix_stream(client_end).p2p().build();
    let (server, client) = zip(server, client).await;
    (server.unwrap(), client.unwrap())
}
