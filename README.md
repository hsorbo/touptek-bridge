# touptek-bridge

Native Linux and macOS tooling for ToupTek microscopes and cameras.

The current component is **[touptek-mcp](mcp/README.md)**, an MCP server with
stdio and Streamable HTTP transports. The repository is a Rust workspace so
additional utilities can live alongside it without being part of the MCP API.

## Layout

```text
touptek-bridge/
├── Cargo.toml       # Workspace and shared package metadata
├── Cargo.lock
├── LICENSE          # MIT
└── mcp/             # touptek-mcp server, platform backends and tests
```

## Supported hardware

- X5FCAM4K8MPA, USB `a547:000b`.
- Firmware-specific controls are enabled only for `bcdDevice=0419`.
- Linux: native V4L2 capture returns original JPEG frames without image processing.
  Private USB controls require explicit permission to interrupt video.
- macOS: AVFoundation capture (decoded by the OS, re-encoded as JPEG).
  Direct and private controls share the USB control pipe with Apple's UVC
  driver, so they do not interrupt video.

Other hardware/firmware is not assumed compatible. This is an independent
project, not an official ToupTek SDK or driver.

## Build and run

Requires Rust 1.89+, a C toolchain, pkg-config and libusb. Linux additionally
needs V4L2 headers and libclang; macOS needs the Xcode command-line tools
(`brew install libusb pkgconf`). The application never invokes external programs.

From the repository root:

```sh
cargo build --release --locked

# Local MCP client:
./target/release/touptek-mcp

# Streamable HTTP on the microscope machine's LAN address:
./target/release/touptek-mcp --transport http --listen 192.168.1.50:8080
```

Replace the example IP with the microscope machine's LAN address. The HTTP MCP
endpoint is `http://192.168.1.50:8080/mcp`. Authentication is optional: set
`TOUPTEK_MCP_TOKEN` to enable bearer authentication.

Without a token, anyone who can reach the endpoint can control the microscope.
Plain HTTP is unencrypted; use only on a trusted LAN, or use HTTPS/VPN protection.
All clients share one serialized hardware worker.

See the **[MCP user guide](mcp/README.md)** for dependencies, client configuration,
tools, hardware limitations, image capture and tests.

## Development

```sh
cargo test --workspace --locked
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo fmt --all --check
```

Hardware-dependent tests are opt-in. The default suite does not change camera
settings or detach the USB driver.

## License

[MIT](LICENSE).
