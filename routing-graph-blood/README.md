# Blood graph builder

This is an **experimental** port of `routing-graph-rs` to [Blood 0.0.30](https://github.com/anomalyco/blood/tree/v0.0.30). It is not used in deployment: Blood is in early pre-alpha and does not guarantee backward compatibility before 1.0. It uses the same algorithm as the Rust importer.

The benchmarks below used Rust 1.98.0 and Blood 0.0.23 on a Ryzen 5 PRO 5650G. Input: Geofabrik `brandenburg-261201.osm.pbf` (298,100,158 bytes; SHA-256 `c1c2c99bc2457c63e1a29381d8fd738cce1addd950448f21abb69a07ed302e24`). One warm-up and five measured runs each in rotating order, eight workers, warm cache, output on tmpfs.

| Median of 5 runs | Rust before (`3c81048`) | Rust now    | Blood       |
| ---------------- | ----------------------- | ----------- | ----------- |
| Wall time        | 6.972 s                 | **1.782 s** | **1.096 s** |
| CPU time         | 19.501 s                | 9.622 s     | 4.131 s     |
| Peak RSS         | 600.3 MiB               | 343.9 MiB   | 315.5 MiB   |

Blood's lead comes from its parser, not the language. The Blood port has a hand-written PBF parser that skips metadata, while the Rust importer uses `osmpbf`, which decodes every field. A throwaway Rust build with an equivalent parser tied with Blood (1.27 s against 1.28 s, before both hashed the source concurrently). It was not kept: about 0.6 s on a one-time job does not justify maintaining a parser. Switching `flate2` to `zlib-rs` alone made no difference.

With four threads, medians of three runs were 7.882 s for Rust before, 2.294 s for Rust now, and 1.433 s for Blood built with `BLOOD_CPU=generic`. Blood's default build needs AVX2, which the J4105 lacks. These runs do not establish performance on the J4105 itself.

Both Rust versions, Blood and the Python importer produced the same graph apart from `dataVersion`'s policy suffix: 2,024,042 nodes, 2,221,676 segments, 525 stations, zero incomplete ways, 116,908,985 bytes. Raw samples: [`benchmarks/graph-builders-2026-12-25.json`](../benchmarks/graph-builders-2026-12-25.json).

To build the Blood port, install Blood 0.0.30 and Clang 16+ (Clang 18+ or Apple Clang 17+ for non-Windows ARM64 targets):

```bash
cd routing-graph-blood
blood test
blood build -o /tmp/routing-graph-blood
cd ..
ROUTING_GRAPH_BINARY=/tmp/routing-graph-blood .venv-routing/bin/python scripts/test-rust-import.py
```

It takes the same arguments as the Rust builder; `BLOOD_THREADS` sets its worker count. Policy changes must be made in both `routing-graph-rs/src/main.rs` and `routing-graph-blood/policy.blood`.
