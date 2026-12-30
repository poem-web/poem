# WebSocket echo benchmark

Run from the workspace root with a release build.

```sh
cargo bench -j 3 -p poem --features websocket-yawc --bench websocket
```

The same Poem handler runs with tungstenite, yawc, and yawc with negotiated
permessage-deflate. Each sample opens a fresh loopback connection and checks
the extension response. One yawc client verifies each echo before sending
the next message. Both peers use one Tokio thread. Compression uses level 1
with no context takeover in either direction.

Each mode gets nine samples in rotating order. Each sample excludes the
handshake and 100 warmup echoes, then times 2,000 echoes. The benchmark
prints the median and range of sample means. Byte counts include WebSocket
headers and masking in both directions. They exclude TCP and HTTP.

## Local measurements

Linux x86-64, Rust 1.100.1, tokio-tungstenite 0.30.0, yawc 0.6.0.
Times are median microseconds per echo. Both plain modes used the same
number of bytes.

| Payload | Tungstenite | yawc | yawc with deflate | Plain bytes | Deflate bytes |
| --- | ---: | ---: | ---: | ---: | ---: |
| 64 repeated bytes | 17.11 | 16.34 | 45.99 | 136 | 42 |
| 4 KiB repeated bytes | 18.95 | 17.52 | 47.53 | 8,204 | 82 |
| 4 KiB seeded noise | 19.52 | 17.89 | 83.01 | 8,204 | 8,218 |
| JSON text, 100 synthetic records | 18.31 | 17.14 | 59.41 | 4,518 | 980 |

## When to opt in

Plain yawc had 4% to 8% lower median echo times here. Several sample ranges
overlapped. The timing includes client work and scheduling. It cannot predict
server throughput under load or latency over a remote network.

Compression saved 78% of WebSocket bytes for JSON and 99% for repeated
4 KiB messages. It increased latency for every payload and added 14 bytes
for noise. Consider compression for repetitive traffic when bandwidth
matters. Measure with application messages before enabling it.
