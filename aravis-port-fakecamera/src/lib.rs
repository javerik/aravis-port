#![forbid(unsafe_code)]
//! An in-process GVCP/GVSP simulator for `aravis-port` tests. Binds a UDP socket for GVCP
//! (discovery/register/memory commands, serving a hand-authored GenICam XML document; loopback
//! on an ephemeral port by default, see [`FakeCameraConfig::gvcp_bind`]) and a second one for
//! GVSP (frame-paced streaming once a client sets up a stream channel and starts acquisition).
//! Frames come from a [`FrameSource`], the built-in test patterns ([`PatternSource`]) unless
//! the caller sets another.

mod gvcp_server;
mod gvsp_server;
mod loss;
mod pattern;
mod registers;
mod source;
mod vendor_xml;
mod xml;

use std::collections::VecDeque;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, UdpSocket};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use aravis_port_core::MacAddress;

use gvcp_server::SharedState;
use gvsp_server::GvspSettings;
use registers::{Identity, RegisterBank};
use source::SharedSource;
use vendor_xml::{VendorDefaults, VendorModel};

pub use gvsp_server::{CHUNK_ID_FRAME_ID, CHUNK_ID_IMAGE, CHUNK_MODE_EXTRA_BYTES};
pub use registers::{feature, pixel_format, scan_type, REGISTER_SPACE_SIZE, SCAN3D_DEFAULT_SCALES};
pub use source::{FrameRequest, FrameSource, PatternSource};
pub use vendor_xml::{
    bytes_per_pixel_for, followed_optional_features, required_feature_problems,
    validate_vendor_xml, RequiredFeatureProblem, ResolvedFeatures, VendorXml,
    DEFAULT_VENDOR_XML_ADDRESS,
};
pub use xml::minimal_genicam_xml;

/// Configuration for a simulated camera.
#[derive(Debug, Clone)]
pub struct FakeCameraConfig {
    pub manufacturer: String,
    pub model: String,
    pub version: String,
    pub serial: String,
    pub mac: MacAddress,
    pub heartbeat_timeout: Duration,
    /// The sensor size, which `WidthMax`/`HeightMax` report and the region (`Width`/`Height`
    /// plus `OffsetX`/`OffsetY`) must fit into. 4096 × 4096 by default.
    pub sensor_width: u32,
    pub sensor_height: u32,
    /// Where GVCP is served: `127.0.0.1:0` (an ephemeral loopback port) by default, or for
    /// example `10.0.0.5:3956` to act as a device on a real interface. The bound IP is what the
    /// bootstrap `CurrentIPAddress` and the discovery ack report. [`FakeCamera::start_on`]
    /// takes an already bound socket instead.
    pub gvcp_bind: SocketAddrV4,
    /// The IP stream, resend and test packets are sent from. `None` uses the GVCP socket's IP,
    /// so packets come from the camera's own address.
    pub gvsp_source_ip: Option<Ipv4Addr>,
    /// The camera's subnet mask (bootstrap `CurrentSubnetMask`), and answer GVCP only from
    /// requesters in that subnet, as a real camera can't reach others by unicast. A camera on
    /// `10.0.0.5` with `255.255.255.0` stays silent to `192.168.1.10`, unless the discovery
    /// command allows a broadcast ack: then it broadcasts the ack to `255.255.255.255` and the
    /// requester's port, as the C6 does. `None`, the default, answers every requester by unicast
    /// and reports `255.0.0.0`.
    ///
    /// A `FORCEIP_CMD` for the camera's MAC changes the address and mask it reports and checks
    /// requesters against; the GVCP socket stays bound where it is.
    pub discovery_netmask: Option<Ipv4Addr>,
    /// How often a new frame is sent while acquisition is active, unless paced from the frame
    /// rate (see [`Self::pace_from_frame_rate`]).
    pub frame_period: Duration,
    /// Pace frames from `AcquisitionFrameRate` while `AcquisitionFrameRateEnable` is set, as a
    /// free-running camera does. Off by default, so tests keep [`Self::frame_period`] (the
    /// power-on enable is set, at 30 Hz).
    pub pace_from_frame_rate: bool,
    /// How many of the last sent frames are kept to answer resends. A resend of an older frame
    /// is answered with "packet unavailable" error packets.
    pub resend_history: usize,
    /// Power-on `GevSCPSPacketSize`, and so the GVSP packet size used to chunk each frame's
    /// payload until a client programs another.
    pub packet_size: u16,
    /// The largest packet that gets from this camera to the client: stream and test packets
    /// (`GevSCPSFireTestPacket`) bigger than this are lost, as on a link with that MTU.
    pub path_mtu: u16,
    /// Whether test packets are sent at all. `false` models a device without support for them.
    pub test_packets: bool,
    /// Answer every packet-resend request with "packet unavailable" error packets (no data)
    /// instead of the packets, like a device whose send buffer already dropped them.
    pub resend_unavailable: bool,
    /// Independent per-packet drop probability (0.0-1.0), applied to each leader/payload/trailer
    /// packet, to drive packet-resend tests.
    pub gvsp_loss_probability: f64,
    /// Optional vendor GenICam XML (`.xml` or `.zip`) served instead of the built-in XML. When
    /// `Some`, the emulator resolves SFNC features (`Width`, `Height`, `PixelFormat`,
    /// `AcquisitionStart`, ...) through [`aravis_port_genicam::GenApiTree`] over its sparse
    /// 32-bit register space.
    pub genicam_xml: Option<VendorXml>,
}

impl Default for FakeCameraConfig {
    fn default() -> Self {
        Self {
            manufacturer: "aravis-port".to_string(),
            model: "FakeCamera".to_string(),
            version: "0.1".to_string(),
            serial: "0001".to_string(),
            mac: MacAddress::new([0x00, 0x11, 0x22, 0x33, 0x44, 0x55]),
            heartbeat_timeout: Duration::from_millis(3000),
            sensor_width: 4096,
            sensor_height: 4096,
            gvcp_bind: SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0),
            gvsp_source_ip: None,
            discovery_netmask: None,
            frame_period: Duration::from_millis(40),
            pace_from_frame_rate: false,
            resend_history: 16,
            packet_size: 1500,
            path_mtu: 9000,
            test_packets: true,
            resend_unavailable: false,
            gvsp_loss_probability: 0.0,
            genicam_xml: None,
        }
    }
}

struct ServerThread {
    stop_tx: Sender<()>,
    join: JoinHandle<()>,
}

/// A running in-process fake camera. GVCP requests are served at [`FakeCamera::local_addr`]
/// (an ephemeral loopback port by default); dropping this value stops both server threads.
pub struct FakeCamera {
    shared: Arc<Mutex<SharedState>>,
    source: SharedSource,
    local_addr: SocketAddrV4,
    gvcp: Option<ServerThread>,
    gvsp: Option<ServerThread>,
}

impl FakeCamera {
    /// Bind GVCP at [`FakeCameraConfig::gvcp_bind`] and start the camera.
    pub fn start(cfg: FakeCameraConfig) -> std::io::Result<Self> {
        // Validate any vendor XML before binding sockets so invalid XML fails cleanly.
        if let Some(ref vendor) = cfg.genicam_xml {
            let _ = validate_vendor_xml(vendor)?;
        }
        let socket = UdpSocket::bind(cfg.gvcp_bind)?;
        Self::start_on(cfg, socket)
    }

    /// Start the camera on an already bound GVCP socket, for sockets with options std can't
    /// set (`SO_REUSEADDR`, broadcast). [`FakeCameraConfig::gvcp_bind`] is ignored. The socket
    /// must be bound to an IPv4 address.
    pub fn start_on(cfg: FakeCameraConfig, socket: UdpSocket) -> std::io::Result<Self> {
        let local_addr = match socket.local_addr()? {
            SocketAddr::V4(v4) => v4,
            SocketAddr::V6(_) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "the GVCP socket must be bound to an IPv4 address",
                ))
            }
        };
        let stream_source_ip = cfg.gvsp_source_ip.unwrap_or(*local_addr.ip());

        let identity = Identity {
            manufacturer: cfg.manufacturer.clone(),
            model: cfg.model.clone(),
            version: cfg.version.clone(),
            serial: cfg.serial.clone(),
            mac: cfg.mac,
            current_ip: *local_addr.ip(),
        };
        let (mut bank, vendor) = if let Some(ref vendor_xml) = cfg.genicam_xml {
            let mut bank = RegisterBank::new_vendor(
                &identity,
                vendor_xml.bytes.clone(),
                vendor_xml.address,
                &vendor_xml.file_name,
            );
            bank.write_u32(
                aravis_port_core::bootstrap::offset::HEARTBEAT_TIMEOUT,
                cfg.heartbeat_timeout.as_millis() as u32,
            );
            bank.write_u32(
                aravis_port_core::bootstrap::offset::STREAM_CHANNEL_0_PACKET_SIZE,
                u32::from(cfg.packet_size),
            );
            let model = VendorModel::new(
                vendor_xml,
                &mut bank,
                VendorDefaults {
                    sensor_width: cfg.sensor_width,
                    sensor_height: cfg.sensor_height,
                },
            )?;
            (bank, Some(model))
        } else {
            let mut bank = RegisterBank::new(
                &identity,
                xml::minimal_genicam_xml(cfg.sensor_width, cfg.sensor_height),
            );
            bank.write_u32(
                aravis_port_core::bootstrap::offset::HEARTBEAT_TIMEOUT,
                cfg.heartbeat_timeout.as_millis() as u32,
            );
            bank.write_u32(
                aravis_port_core::bootstrap::offset::STREAM_CHANNEL_0_PACKET_SIZE,
                u32::from(cfg.packet_size),
            );
            (bank, None)
        };

        // Ensure configured packet_size wins if the XML didn't override it.
        if cfg.packet_size != 1500 {
            bank.write_u32(
                aravis_port_core::bootstrap::offset::STREAM_CHANNEL_0_PACKET_SIZE,
                u32::from(cfg.packet_size),
            );
        }
        {
            use aravis_port_core::bootstrap::{ip_config, offset};
            let mask = cfg.discovery_netmask.unwrap_or(Ipv4Addr::new(255, 0, 0, 0));
            bank.write_u32(offset::CURRENT_SUBNET_MASK, u32::from(mask));
            bank.write_u32(
                offset::SUPPORTED_IP_CONFIG,
                ip_config::PERSISTENT | ip_config::DHCP | ip_config::LLA,
            );
            bank.write_u32(offset::CURRENT_IP_CONFIG, ip_config::DHCP | ip_config::LLA);
        }
        // Broadcast acks to requesters outside the subnet.
        socket.set_broadcast(true)?;

        let shared = Arc::new(Mutex::new(SharedState {
            bank,
            vendor,
            sensor_width: cfg.sensor_width,
            sensor_height: cfg.sensor_height,
            controller: None,
            heartbeat_deadline: Instant::now(),
            packet_size: cfg.packet_size,
            path_mtu: cfg.path_mtu,
            test_packets: cfg.test_packets,
            resend_unavailable: cfg.resend_unavailable,
            subnet_only: cfg.discovery_netmask.is_some(),
            stream_source_ip,
            history: VecDeque::new(),
            history_len: cfg.resend_history,
            unresponsive: false,
        }));
        let source: SharedSource = Arc::new(Mutex::new(Box::new(PatternSource)));

        // GVSP first: a source IP that can't be bound fails here without a GVCP thread to stop.
        let (gvsp_stop_tx, gvsp_join) = gvsp_server::spawn(
            shared.clone(),
            source.clone(),
            GvspSettings {
                source_ip: stream_source_ip,
                frame_period: cfg.frame_period,
                pace_from_frame_rate: cfg.pace_from_frame_rate,
                packet_size: cfg.packet_size,
                loss_probability: cfg.gvsp_loss_probability,
            },
        )?;
        let (gvcp_stop_tx, gvcp_join) =
            gvcp_server::spawn(socket, shared.clone(), cfg.heartbeat_timeout);

        Ok(Self {
            shared,
            source,
            local_addr,
            gvcp: Some(ServerThread {
                stop_tx: gvcp_stop_tx,
                join: gvcp_join,
            }),
            gvsp: Some(ServerThread {
                stop_tx: gvsp_stop_tx,
                join: gvsp_join,
            }),
        })
    }

    /// The address/port this camera's GVCP server is listening on.
    pub fn local_addr(&self) -> SocketAddrV4 {
        self.local_addr
    }

    /// Replace the frame source, also while streaming: the next frame comes from `source`.
    /// Frames sent before keep their bytes for resends.
    pub fn set_frame_source(&self, source: impl FrameSource + 'static) {
        *self.source.lock().unwrap_or_else(|e| e.into_inner()) = Box::new(source);
    }

    /// Read a register directly (bypassing GVCP), for test assertions.
    pub fn peek_register(&self, address: u32) -> u32 {
        self.shared.lock().unwrap().bank.read_u32(address)
    }

    /// Write a register directly (bypassing GVCP and access control), for test setup.
    pub fn poke_register(&self, address: u32, value: u32) {
        let mut state = self.shared.lock().unwrap();
        state.bank.write_u32(address, value);
        gvcp_server::after_write(&mut state, address, 4);
    }

    /// Snapshot the camera's currently resolved SFNC features (works in both built-in and
    /// vendor-XML modes).
    pub fn resolved_features(&self) -> ResolvedFeatures {
        let state = self.shared.lock().unwrap();
        if let Some(ref vendor) = state.vendor {
            vendor.resolved().clone()
        } else {
            ResolvedFeatures::from_builtin_bank(
                &state.bank,
                state.sensor_width,
                state.sensor_height,
            )
        }
    }

    /// Program the ROI (`OffsetX`, `OffsetY`, `Width`, `Height`) in either built-in or
    /// vendor-XML mode.
    pub fn set_region(&self, offset_x: u32, offset_y: u32, width: u32, height: u32) {
        let mut state = self.shared.lock().unwrap();
        let state = &mut *state;
        if let Some(ref mut vendor) = state.vendor {
            vendor.set_region(&mut state.bank, offset_x, offset_y, width, height);
        } else {
            state.bank.write_u32(feature::OFFSET_X, offset_x);
            state.bank.write_u32(feature::OFFSET_Y, offset_y);
            state.bank.write_u32(feature::WIDTH, width);
            state.bank.write_u32(feature::HEIGHT, height);
        }
    }

    /// Program `PixelFormat` by symbolic entry name (e.g. `"Mono8"`, `"Mono16"`, `"Coord3D_C16"`)
    /// in either built-in or vendor-XML mode.
    pub fn set_pixel_format_symbolic(&self, name: &str) -> Result<(), String> {
        let mut state = self.shared.lock().unwrap();
        let state = &mut *state;
        if let Some(ref mut vendor) = state.vendor {
            vendor.set_pixel_format_symbolic(&mut state.bank, name)
        } else {
            let pf = match name {
                "Mono8" => pixel_format::MONO8,
                "Mono10" => pixel_format::MONO10,
                "Mono16" => pixel_format::MONO16,
                "Coord3D_C16" => pixel_format::COORD3D_C16,
                other => return Err(format!("unknown built-in PixelFormat '{other}'")),
            };
            state.bank.write_u32(feature::PIXEL_FORMAT, pf);
            Ok(())
        }
    }

    /// Program `DeviceScanType` by symbolic entry name (`"Areascan"` or `"Linescan3D"`) in either
    /// built-in or vendor-XML mode.
    pub fn set_device_scan_type_symbolic(&self, name: &str) -> Result<(), String> {
        let mut state = self.shared.lock().unwrap();
        let state = &mut *state;
        if let Some(ref mut vendor) = state.vendor {
            vendor.set_device_scan_type_symbolic(&mut state.bank, name)
        } else {
            let scan = if name.eq_ignore_ascii_case("Linescan3D") {
                scan_type::LINESCAN3D
            } else {
                scan_type::AREASCAN
            };
            state.bank.write_u32(feature::DEVICE_SCAN_TYPE, scan);
            gvcp_server::after_write(state, feature::DEVICE_SCAN_TYPE, 4);
            Ok(())
        }
    }

    /// Set the calibration the built-in XML's `Scan3dCoordinateScale`/`Scan3dCoordinateOffset`
    /// report, as `(scale, offset)` in mm for CoordinateA, B and C. A vendor XML describes its
    /// own Scan3d features, so this fails in vendor-XML mode.
    pub fn set_scan3d_calibration(&self, coordinates: [(f32, f32); 3]) -> Result<(), String> {
        let mut state = self.shared.lock().unwrap();
        if state.vendor.is_some() {
            return Err("a vendor XML's Scan3d features are its own".into());
        }
        for (i, (scale, offset)) in coordinates.into_iter().enumerate() {
            let at = 4 * i as u32;
            state
                .bank
                .write_u32(feature::SCAN3D_COORDINATE_SCALE + at, scale.to_bits());
            state
                .bank
                .write_u32(feature::SCAN3D_COORDINATE_OFFSET + at, offset.to_bits());
        }
        Ok(())
    }

    /// Program `AcquisitionFrameRateEnable` and `AcquisitionFrameRate` in either built-in or
    /// vendor-XML mode.
    pub fn set_frame_rate(&self, enabled: bool, hz: f32) {
        let mut state = self.shared.lock().unwrap();
        let state = &mut *state;
        if let Some(ref mut vendor) = state.vendor {
            vendor.set_frame_rate(&mut state.bank, enabled, hz);
        } else {
            state
                .bank
                .write_u32(feature::FRAME_RATE_ENABLE, u32::from(enabled));
            state.bank.write_u32(feature::FRAME_RATE, hz.to_bits());
        }
    }

    /// Stop acquisition in either built-in or vendor-XML mode.
    pub fn stop_acquisition(&self) {
        let mut state = self.shared.lock().unwrap();
        let state = &mut *state;
        if let Some(ref mut vendor) = state.vendor {
            vendor.stop_acquisition(&mut state.bank);
        } else {
            state.bank.write_u32(feature::ACQUISITION_ACTIVE, 0);
        }
    }

    /// Make the camera drop off the network (`true`) or come back (`false`), as a pulled cable or
    /// a power cut would: while unresponsive every GVCP request, discovery included, goes
    /// unanswered and no stream packet is sent. Its state is kept, so it comes back as it was,
    /// except that a controller whose heartbeats went unanswered past the heartbeat timeout has
    /// lost its privilege by then.
    pub fn set_unresponsive(&self, unresponsive: bool) {
        self.shared.lock().unwrap().unresponsive = unresponsive;
    }

    /// The address of the client currently holding control-channel privilege, if any.
    pub fn controller(&self) -> Option<SocketAddr> {
        self.shared.lock().unwrap().controller
    }

    /// The raw GenICam XML this camera serves, for test assertions against fetched copies.
    pub fn xml_bytes(&self) -> Vec<u8> {
        self.shared.lock().unwrap().bank.xml.clone()
    }
}

impl Drop for FakeCamera {
    fn drop(&mut self) {
        for thread in [self.gvcp.take(), self.gvsp.take()].into_iter().flatten() {
            let _ = thread.stop_tx.send(());
            let _ = thread.join.join();
        }
    }
}
