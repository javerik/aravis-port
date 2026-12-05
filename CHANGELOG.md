# Changelog

All notable changes to this project are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and the project uses
[Semantic Versioning](https://semver.org/) (before 1.0, a breaking change bumps the minor version).
All crates in the workspace share one version.

## [Unreleased]

## [0.4.0] - 2026-12-05

Discovery through every network interface, also of cameras whose IP is outside their
interface's subnet, and ForceIP to give such a camera a new address (#7).

### Added

- `net::interfaces()` and `NetworkInterface`: the local IPv4 addresses with their netmask and
  broadcast address, without `unsafe` or new dependencies. Linux reads `/proc/net/fib_trie` and
  `/proc/net/route`; Windows parses `route.exe print -4` and macOS/BSD parse `/sbin/ifconfig`.
- `DiscoveryOptions::all_interfaces(timeout)`: discover through every local interface, falling back
  to `0.0.0.0` if they can't be listed.
- `net::force_ip` (GVCP `FORCEIP_CMD`, `gvcp::ForceIpCmd`): give a camera found by discovery a new
  address, also when it's outside its interface's subnet; the camera is rediscovered until it
  reports the address. `Device::set_persistent_ip` stores the address across restarts. Example:
  `force_ip`.
- `DiscoveredDevice::{current_subnet_mask, current_gateway, interface_addr}` and
  `is_in_interface_subnet()`; `DiscoveryAck`/`BootstrapView::{current_subnet_mask,
  current_gateway}`; `MacAddress: FromStr`.
- Fake camera: answers discovery from outside its subnet with a broadcast ack when the command
  allows it, handles `FORCEIP_CMD`, and reports `CurrentSubnetMask` and the IP-configuration
  registers.

### Changed

- **Breaking:** `DiscoveredDevice` has new public fields (`current_subnet_mask`,
  `current_gateway`, `interface_addr`), so a struct literal of it no longer compiles.
- **Breaking:** `gvcp::Command::ByeCmd`/`ByeAck` are renamed `ForceIpCmd`/`ForceIpAck`: codes
  `0x0004`/`0x0005` are `FORCEIP` in GigE Vision. The old names remain as deprecated constants,
  but an exhaustive `match` on `Command` must name the new variants.
- **Breaking:** minimum supported Rust version is 1.86 (was 1.82), required by quick-xml 0.42.
- `aravis_port::discover()` discovers through every local interface, as Aravis does, not only
  the network of the default route. A camera on a second NIC no longer needs an explicit bind
  address.
- `net::discover` listens on all bind addresses concurrently, so a round takes about one
  `timeout` instead of one per address. A bind address that fails is logged and skipped; the
  round fails only if every address fails.
- Dependencies: `quick-xml` 0.36 → 0.42, `thiserror` 1 → 2. `aravis-port-fakecamera` no longer
  depends on `rand`, which it never used.
- CI: `actions/checkout` v4 → v7.

### Fixed

- Discovery finds a camera whose IP is outside its interface's subnet. Such a camera answers
  only with a broadcast ack, which a socket bound to the interface address never received on
  Linux; a second socket bound to `255.255.255.255` on the same port now does (verified against
  a C6 at 169.253.14.105/16 on a 169.254.1.1/16 NIC).
- GenICam XML: entity and character references (`&lt;`, `&amp;`, `&#60;`, ...) are resolved
  under quick-xml 0.42, which reports them separately from the text around them, and the
  whitespace around them is kept (`A &lt; B` stays `A < B`). An unknown entity or an invalid
  character reference is now an error instead of being dropped.

## [0.3.0] - 2026-12-02

Streaming fixes for late, duplicate and resent packets (rustcamserve#144, rustcamserve#148),
stream statistics, and the fake camera as a networked device with vendor GenICam XML.

### Added

- Stream statistics: `StreamHandle::statistics()` (on `aravis_port::StreamHandle` and
  `aravis_port_stream::StreamHandle`) returns a `StreamStatistics` snapshot of the counters since
  the stream started: frames per outcome, frames started without their leader, packets received,
  discarded as late, duplicate, with an error status, dropped for lack of a buffer, malformed or
  filled by a resend, and resend requests sent and packets requested. They tell network loss
  from receiver-side loss (rustcamserve#146).
- Example `stream_stats`: streams a live camera for a fixed time with the channel API and prints
  frames, fps, MiB/s, incomplete frames by status, lost ids, out-of-order deliveries and the
  statistics.
- Fake camera: `FakeCamera::set_unresponsive` takes the camera off the network and back: GVCP
  requests (discovery included) go unanswered and no stream packet is sent meanwhile.
- `Camera::connect_addr_with_config` connects with explicit GVCP retry/timeout and heartbeat
  settings (`DeviceConfig`), which also set how soon `has_control` reports a silent camera.
- Fake camera as a networked device: `FakeCameraConfig::gvcp_bind` (default `127.0.0.1:0`) or
  `FakeCamera::start_on` with an already bound socket, and `gvsp_source_ip` (default: the GVCP
  IP) for stream, resend and test packets. `CurrentIPAddress` and the discovery ack report the
  bound IP.
- Fake camera: `discovery_netmask` answers discovery only from requesters in the camera's
  subnet (default: everyone).
- Fake camera: a `FrameSource` trait (also implemented for closures) is asked for each frame's
  payload with the region, pixel format (value and name), frame id and timestamp.
  `PatternSource`, the built-in patterns, is the default, and `FakeCamera::set_frame_source`
  swaps the source while streaming.
- Fake camera: with `pace_from_frame_rate`, frames are paced from `AcquisitionFrameRate` while
  `AcquisitionFrameRateEnable` is set. `frame_period` stays the default.
- Fake camera: `sensor_width`/`sensor_height` (default 4096 × 4096) set what `WidthMax` and
  `HeightMax` report.
- Fake camera: vendor GenICam XML mode (`FakeCameraConfig::genicam_xml: Option<VendorXml>`,
  `validate_vendor_xml`, `FakeCamera::resolved_features`). Serves raw `.xml` or `.zip` blobs at a
  configurable 32-bit address (`DEFAULT_VENDOR_XML_ADDRESS = 0x0100_0000`), backs the 32-bit
  register space with sparse memory, seeds `<Value>` defaults (`GenApiTree::apply_defaults`), and
  resolves SFNC features (`Width`, `Height`, `OffsetX`, `OffsetY`, `WidthMax`, `HeightMax`,
  `SensorWidth`, `SensorHeight`, `PixelFormat`, `PayloadSize`, `AcquisitionStart`/
  `AcquisitionStop`, `AcquisitionFrameRate(Enable)`, `TLParamsLocked`, `DeviceScanType`,
  `GevSCPSPacketSize`) through `aravis-port-genicam` on writes touching their backing registers.
- Fake camera: `Scan3dCoordinateScale`/`Scan3dCoordinateOffset` of CoordinateA/B/C are backed
  by registers (`feature::SCAN3D_COORDINATE_SCALE`/`_OFFSET`), and
  `FakeCamera::set_scan3d_calibration` sets them. The power-on values are the former fixed ones
  (`SCAN3D_DEFAULT_SCALES`: A 0.05, B 0.1, C 0.001 mm, offsets 0), now as `f32`.
- `aravis-port-core::zip`: single-file `.zip`/DEFLATE helpers (`extract_first_file`, `is_zip`,
  `store_single_file`, `deflate_single_file`), shared by `aravis-port-device` and
  `aravis-port-fakecamera`.
- `GenApiTree::parse_located` returns a `LocatedError` with the byte offset of an XML syntax
  error or of the node that could not be built, and `LocatedError::line_column`. The DOM records
  each element's offset (`XmlElement::offset`).
- Fake camera: `required_feature_problems` lists every required SFNC feature a vendor XML lacks
  or mistypes (`validate_vendor_xml` still fails on the first), and `followed_optional_features`
  the optional ones the fake camera follows. `minimal_genicam_xml` (the built-in XML) is public.

### Changed

- **Breaking:** `FakeCameraConfig` has new public fields (`sensor_width`, `sensor_height`,
  `gvcp_bind`, `gvsp_source_ip`, `discovery_netmask`, `pace_from_frame_rate`, `resend_history`,
  `genicam_xml`), so a struct literal without `..Default::default()` no longer compiles.
- **Breaking:** GenICam parsing rejects a document with an unclosed element instead of accepting it.
- Fake camera: resends replay the last `resend_history` (default 16) frames as sent, instead of
  regenerating the pattern from the current registers. Older frames are answered with "packet
  unavailable". Frames are due one period after the previous one rather than one period after
  the previous send finished.

### Fixed

- Stream: a gap shortly before a frame's trailer is now requested once it is overdue even while
  only newer frames' packets arrive. Open frames were checked for overdue packets only when one
  of their own packets arrived or the socket had been idle for 5 ms, so such a gap sat out
  `frame_retention` and the frame closed as `MissingPackets` (about 1 in 1300 frames on an AT
  C7 at ~296 MiB/s). All open frames are now checked at most once per `initial_packet_timeout`.
  A `debug!` line describes every frame closed incomplete (rustcamserve#148).

- Stream: a packet of a frame that was already closed (a duplicate, or a resend answer
  arriving after the frame completed or was given up) no longer opens a second, leaderless frame
  under the same id, which took a pool buffer and was delivered as `Timeout` 100 ms later. Like
  Aravis, packets of frames up to 100 ids behind the last frame started are discarded; ids
  further behind are a restart of the frame counter (rustcamserve#144).
- Stream: standard (16-bit) frame ids are compared across their wraparound, so a stream keeps
  going past frame 65535. A duplicate packet of an open frame no longer rewrites its data.

## [0.2.0] - 2026-10-08

First release of the umbrella crate `aravis-port` and of `aravis-port-device` and
`aravis-port-fakecamera`.

### Changed

- **Breaking:** `aravis-port-memory` is folded into `aravis-port-core` (as `core::memory`), and
  `aravis-port-net` into `aravis-port-device` (as `device::net`). Both old crates are retired. The
  umbrella crate still exposes `aravis_port::memory` and `aravis_port::net`.
- `discover` applies its timeout per bind address, so a multi-NIC discovery round no longer
  returns only the first interface's cameras. A round now takes up to `n * timeout`.
- `Camera::open_stream` programs `GevSCPSPacketSize` before reading `PayloadSize` (the AT C6's
  payload size depends on it).
- Minimum supported Rust version is 1.82.

### Added

- Umbrella API: `Camera::device()`/`device_mut()`, the `Device`/`DeviceConfig`/`FeatureValue` and
  buffer-pool re-exports, `StreamConfig`, and `start_stream_with_config` /
  `start_stream_channel_with_config`.
- `Device::genicam_xml()` and `feature_kind()` (also on `Camera`).
- GenICam: `String` and `StructReg`/`StructEntry` nodes, `pIsAvailable` (`is_available`),
  `pIsLocked` (`is_locked`, `lock_depends_on`), `feature_info` with enumeration entry states, and
  `invalidate_cache`.
- Chunk data: `ChunkDataAccess` in genicam and `Camera::read_chunk`.
- GVSP multi-part payloads (content type 7), as streamed by the AT C6.
- Packet size: `Camera::stream_packet_size`, `test_packet_size` and `auto_packet_size`
  (`PacketSizeSearch`/`PacketSizeOutcome`), and on `Device` the don't-fragment flag and test-packet
  firing (`bootstrap::stream_packet_size` bits).
- GenICam 1.0 legacy register access (READREG/WRITEREG for 4-byte features) for schema < 1.1.0 and
  quirk-listed devices such as the C6.
- `LiveCamIntegrationTests` (`aravis-port/tests/live_cam_integration_tests.rs`), run against a real
  camera with `--serial <SN>`.
- Fake camera: Mono10/Mono16 patterns, `OffsetX`/`OffsetY`/`WidthMax`/`HeightMax`, frame rate,
  software trigger, `ReverseX`, `GevSCPSPacketSize` with a path MTU and test packets,
  `resend_unavailable`, and a C6-like `Linescan3D` mode streaming `Coord3D_C16` profiles.

### Fixed

- The GVSP payload stride now accounts for the IP and UDP headers inside `GevSCPSPacketSize`.
  Before, frames carried 28-byte zero gaps per packet while still closing as `Success`.
- A resend answered with a data-less "packet unavailable" error packet is no longer counted as
  received, so such a frame closes as `MissingPackets` instead of `Success` with a short tail.
- Several GenICam node evaluation fixes.

## [0.1.0] - 2026-07-23

Initial release of `aravis-port-core`, `aravis-port-genicam`, `aravis-port-stream`,
`aravis-port-memory` and `aravis-port-net`.

[Unreleased]: https://github.com/javerik/aravis-port/compare/v0.4.0...HEAD
[0.4.0]: https://github.com/javerik/aravis-port/compare/v0.3.0...v0.4.0
[0.3.0]: https://github.com/javerik/aravis-port/compare/v0.2.0...v0.3.0
[0.2.0]: https://github.com/javerik/aravis-port/compare/7293f66...v0.2.0
[0.1.0]: https://github.com/javerik/aravis-port/commit/7293f66
