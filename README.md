# trash

[![Crates.io](https://img.shields.io/crates/v/trash?color=mediumvioletred)](https://crates.io/crates/trash)
[![Docs.rs](https://docs.rs/trash/badge.svg)](https://docs.rs/trash)

**This crate is unmaintained.** `5.4.2` is the final planned release. No further bug fixes, security fixes, or support are planned. Existing releases remain available on crates.io, and the source remains available under the MIT license. If you need ongoing support, plan to use a maintained alternative or maintain a fork.

## About

`trash` moves files and directories to the operating system's Trash or Recycle Bin. It supports Windows, macOS, and the Freedesktop Trash specification on Linux, FreeBSD, OpenBSD, NetBSD, and DragonFly BSD. The optional XDG Desktop Portal backend is available on Linux and FreeBSD.

See the API documentation for [Linux](https://docs.rs/trash/latest/trash/), [macOS](https://docs.rs/trash/latest/aarch64-apple-darwin/trash/), or [Windows](https://docs.rs/trash/latest/x86_64-pc-windows-msvc/trash/) for feature selection and platform-specific behavior.

## Usage

```toml
# In Cargo.toml
[dependencies]
trash = "5.4.2"
```

```rust
// In main.rs
fn main() -> Result<(), trash::Error> {
    trash::delete("file.txt")?;
    trash::delete_all(["old.log", "old-folder"])?;
    Ok(())
}
```

`delete_all` is not atomic: if it returns an error, some items may already be in the trash. On Windows and with the Freedesktop backend, `trash::os_limited` can list and restore items or purge them permanently.
