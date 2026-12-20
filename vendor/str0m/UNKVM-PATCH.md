# str0m 0.26.0, patched for unkvm

Copy of `src/`, `Cargo.toml`, `LICENSE-MIT.txt` and `README.md` of the str0m 0.26.0 crate
(crates.io, MIT OR Apache-2.0; the Apache-2.0 text is in `src/packet/LICENSE-APACHE.txt`),
used through `[patch.crates-io]` in unkvm's Cargo.toml. One change:

- `src/packet/mod.rs`, `src/packet/vp8.rs`: the VP8 packetiser str0m creates for
  `Writer::write` sends a PictureID (`Vp8Packetizer::with_picture_id()`); upstream 0.26
  uses `Vp8Packetizer::default()`, which has none, and offers no way to turn it on.
  With a PictureID, browsers (libwebrtc's VP8 reference finder) can tell which frames are
  still decodable after a loss instead of relying on RTP sequence numbers alone.

`diff -ru <registry>/str0m-0.26.0/src src` shows the whole change. Drop this directory and
the `[patch.crates-io]` entry once upstream str0m sends a PictureID by itself.
