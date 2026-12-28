# quick-xml

**BackOtter:** this is quick-xml 0.39.4 from crates.io (MIT: LICENSE-MIT.md),
vendored into BackOtter's rustic_core and swapped in for crates.io's 0.39
through `[patch.crates-io]`, with two fixes of 0.41.0 and their tests, taken as
they are there:

- RUSTSEC-2026-0194: the check for repeated attributes on a tag
  (`src/events/attributes.rs`) takes time in proportion to their number, not
  to its square.
- RUSTSEC-2026-0195: `NamespaceResolver::push` (`src/name.rs`) refuses a tag
  with more than 256 namespace declarations.

They are the whole difference of those two files between 0.40.1 and 0.41.0.
0.41 also gives `NsReader` a `resolver_mut()`, to change that limit, which is
left out. Everything else is as released.

opendal 0.57 asks for quick-xml 0.39, and reads with it what the S3, Azure,
WebDAV and other XML services answer. It goes when opendal moves past 0.57
(BACKOTTER.md, "Rust 1.85"). The tests: `cargo test --lib` in this directory.
