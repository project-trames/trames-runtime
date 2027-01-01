# Async sockets on one IP device

Enable `async` on `trames-tcpip-core` from 0.21. The examples also use
`dns` for host names. All three use the same `Stack`. It owns the device,
interface and socket table. An endpoint borrows the stack exclusively.
For multiple concurrent streams on one owner use [Driver::until](../crates/trames-tcpip-core/src/asynchronous.rs).
For independent workers see [TCP queue ownership](connections.md).

## Configure a client

Supply a layer-3 `AsyncDevice` and a function returning fresh random
16-bit values from a cryptographically secure platform source. The stack
uses separate draws for the secret interface key, seed, ports and queries.
Only the examples use `std` to collect different errors in one result.

```rust
use std::{error::Error, net::SocketAddr, time::Duration};
use trames_tcpip_core::{
    asynchronous::{AsyncDevice, Stack},
    iface::IpCidr,
    socket::tcp::BufferBudget,
};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

pub fn endpoint<D: AsyncDevice>(device: D, random: fn() -> u16) -> Result<Stack<D>> {
    Ok(Stack::builder(device, random)
        .address(IpCidr::new("192.0.2.10".parse()?, 24))
        .dns("192.0.2.53".parse()?)
        .tcp_buffers(BufferBudget::autotuned(4096, 65536)?, BufferBudget::fixed(8192))
        .socket_limit(64)
        .timeout(Duration::from_secs(10))
        .build()?)
}

pub async fn request<D: AsyncDevice>(stack: &mut Stack<D>) -> Result<Vec<u8>> {
    let mut stream = stack.connect_host("example.org", 80).await?;
    stream.write_all(b"GET / HTTP/1.0\r\nHost: example.org\r\n\r\n").await?;
    let mut buf = [0; 1024];
    let n = stream.read(&mut buf).await?;
    Ok(buf[..n].to_vec())
}
```

The example returns only the first chunk. A zero-length read with a
nonempty buffer signals EOF. For numeric addresses omit `.dns(...)` and
use `stack.connect("192.0.2.20:80".parse()?).await?`. This chooses an
unused local TCP port in 49152–65535. For explicit binding use
`tcp::Socket::try_connect` with an interface context and a nonzero port.

DNS uses the stack's resolver cache and races IPv6 and IPv4. Reserve slots
for a UDP query socket, possible TCP DNS fallback and the connection
attempts. A cancelled open releases its sockets and readiness registration.
Data already given to the network may still arrive. The default host-name
deadline is 30 seconds. Other operations have no application deadline by
default. Configuring `timeout` gives each operation one relative timeout.

## Accept sequentially

```rust
pub async fn echo<D: AsyncDevice>(stack: &mut Stack<D>, addr: SocketAddr) -> Result<()> {
    let mut listener = stack.listen(addr)?;
    let mut buf = [0; 1024];
    loop {
        let (mut stream, _peer) = listener.accept().await?;
        loop {
            let n = stream.read(&mut buf).await?;
            if n == 0 { break }
            stream.write_all(&buf[..n]).await?;
        }
        stream.shutdown().await?;
    }
}
```

The listener keeps one pending connection when capacity permits. The next
handshake can overlap the accepted stream. The next call to `accept`
requires the previous stream to have released its borrow. A timed-out or
cancelled accept keeps the pending slot. Dropping the listener discards it.

- `write` returns the length of one accepted prefix. `write_all` uses
  a single deadline across prefixes. On failure `WriteError::written`
  counts accepted bytes. Cancellation can leave a prefix queued without
  returning its length. Use `write` if you need cancellable progress.
- `drain` waits for TCP acknowledgements. `shutdown` half-closes the write
  side and waits for FIN acknowledgement. The read side remains available.
- Dropping a stream starts final close. Keep driving the stack for delivery.
  Closing sockets count toward the limit. The stack retires abandoned
  closes after 60 seconds and respects TCP's own TIME_WAIT timer.
  If a limit blocks admission, advance `stack.poll()` and check readiness
  and `stack.poll_at()` before retrying.

## Send and receive UDP

```rust
pub async fn udp_echo<D: AsyncDevice>(stack: &mut Stack<D>, addr: SocketAddr) -> Result<()> {
    let mut socket = stack.bind_udp(addr)?;
    loop {
        let (bytes, meta) = socket.recv_from().await?;
        socket.send_to(&bytes, meta.endpoint).await?;
    }
}
```

Each direction allows 32 datagrams and 64 KiB. A successful send admits
the datagram locally. Dropping a UDP socket removes its remaining queue.

## Device and event loop

`AsyncDevice` provides an IP device, monotonic clock and one replaceable
readiness registration. Recheck readiness after installing the waker.
Include any link timers and advance link configuration in `prepare`.
Gateway and neighbor handling belong to the device or routing layer.

No background task is spawned. Between operations on an idle stack, call
`poll` on device or timer events and follow [the scheduling rules](connections.md#drive-the-next-turn).
`into_parts` transfers the device, interface and table back to the caller,
including responsibility for closing sockets. The
[two-endpoint tests](../crates/trames-tcpip-core/tests/async/stack.rs)
show the handshake, short writes, DNS, deadlines and teardown.
