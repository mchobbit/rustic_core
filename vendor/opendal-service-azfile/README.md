# opendal-service-azfile

**BackOtter:** this is opendal-service-azfile 0.57.0 from crates.io (Apache
OpenDAL, Apache-2.0: LICENSE-APACHE at the root of this repository), vendored
into BackOtter's rustic_core and swapped in for crates.io's through
`[patch.crates-io]`, with one change, marked `BackOtter:` in `src/error.rs`:
an `if` with let chains, which need Rust 1.88, is nested instead. The release
declares Rust 1.85 and doesn't build with it. Everything else is as released.

It goes when opendal moves past 0.57 (BACKOTTER.md, "Rust 1.85").
