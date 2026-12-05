use std::net::Ipv4Addr;

use crate::bootstrap::{offset, BootstrapView};
use crate::error::{Error, Result};
use crate::gvcp::header::Command;
use crate::mac::MacAddress;

/// Maximum payload size for a single `READ_MEMORY`/`WRITE_MEMORY` transaction. Larger requests
/// must be chunked by the caller.
pub const GVCP_DATA_SIZE_MAX: usize = 512;

/// A GVCP payload that can be encoded for the wire and decoded from an ack/cmd body.
pub trait GvcpPayload: Sized {
    /// The command expected on the ack half of this payload's transaction.
    const ACK_COMMAND: Command;

    fn encode(&self) -> Vec<u8>;
    fn decode(bytes: &[u8]) -> Result<Self>;
}

fn require_len(bytes: &[u8], need: usize) -> Result<()> {
    if bytes.len() < need {
        Err(Error::Truncated {
            need,
            got: bytes.len(),
        })
    } else {
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReadRegisterCmd {
    pub address: u32,
}

impl GvcpPayload for ReadRegisterCmd {
    const ACK_COMMAND: Command = Command::ReadRegisterAck;
    fn encode(&self) -> Vec<u8> {
        self.address.to_be_bytes().to_vec()
    }
    fn decode(bytes: &[u8]) -> Result<Self> {
        require_len(bytes, 4)?;
        Ok(Self {
            address: u32::from_be_bytes(bytes[0..4].try_into().unwrap()),
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReadRegisterAck {
    pub value: u32,
}

impl GvcpPayload for ReadRegisterAck {
    const ACK_COMMAND: Command = Command::ReadRegisterAck;
    fn encode(&self) -> Vec<u8> {
        self.value.to_be_bytes().to_vec()
    }
    fn decode(bytes: &[u8]) -> Result<Self> {
        require_len(bytes, 4)?;
        Ok(Self {
            value: u32::from_be_bytes(bytes[0..4].try_into().unwrap()),
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WriteRegisterCmd {
    pub address: u32,
    pub value: u32,
}

impl GvcpPayload for WriteRegisterCmd {
    const ACK_COMMAND: Command = Command::WriteRegisterAck;
    fn encode(&self) -> Vec<u8> {
        let mut buf = Vec::with_capacity(8);
        buf.extend_from_slice(&self.address.to_be_bytes());
        buf.extend_from_slice(&self.value.to_be_bytes());
        buf
    }
    fn decode(bytes: &[u8]) -> Result<Self> {
        require_len(bytes, 8)?;
        Ok(Self {
            address: u32::from_be_bytes(bytes[0..4].try_into().unwrap()),
            value: u32::from_be_bytes(bytes[4..8].try_into().unwrap()),
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WriteRegisterAck {
    pub data_index: u32,
}

impl GvcpPayload for WriteRegisterAck {
    const ACK_COMMAND: Command = Command::WriteRegisterAck;
    fn encode(&self) -> Vec<u8> {
        self.data_index.to_be_bytes().to_vec()
    }
    fn decode(bytes: &[u8]) -> Result<Self> {
        require_len(bytes, 4)?;
        Ok(Self {
            data_index: u32::from_be_bytes(bytes[0..4].try_into().unwrap()),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadMemoryCmd {
    pub address: u32,
    /// Number of bytes requested; must be `<= GVCP_DATA_SIZE_MAX`.
    pub size: u16,
}

impl GvcpPayload for ReadMemoryCmd {
    const ACK_COMMAND: Command = Command::ReadMemoryAck;
    fn encode(&self) -> Vec<u8> {
        let mut buf = Vec::with_capacity(8);
        buf.extend_from_slice(&self.address.to_be_bytes());
        buf.extend_from_slice(&(self.size as u32).to_be_bytes());
        buf
    }
    fn decode(bytes: &[u8]) -> Result<Self> {
        require_len(bytes, 8)?;
        let size = u32::from_be_bytes(bytes[4..8].try_into().unwrap());
        Ok(Self {
            address: u32::from_be_bytes(bytes[0..4].try_into().unwrap()),
            size: (size & 0xffff) as u16,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadMemoryAck {
    pub address: u32,
    pub data: Vec<u8>,
}

impl GvcpPayload for ReadMemoryAck {
    const ACK_COMMAND: Command = Command::ReadMemoryAck;
    fn encode(&self) -> Vec<u8> {
        let mut buf = Vec::with_capacity(4 + self.data.len());
        buf.extend_from_slice(&self.address.to_be_bytes());
        buf.extend_from_slice(&self.data);
        buf
    }
    fn decode(bytes: &[u8]) -> Result<Self> {
        require_len(bytes, 4)?;
        Ok(Self {
            address: u32::from_be_bytes(bytes[0..4].try_into().unwrap()),
            data: bytes[4..].to_vec(),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WriteMemoryCmd {
    pub address: u32,
    pub data: Vec<u8>,
}

impl GvcpPayload for WriteMemoryCmd {
    const ACK_COMMAND: Command = Command::WriteMemoryAck;
    fn encode(&self) -> Vec<u8> {
        let mut buf = Vec::with_capacity(4 + self.data.len());
        buf.extend_from_slice(&self.address.to_be_bytes());
        buf.extend_from_slice(&self.data);
        buf
    }
    fn decode(bytes: &[u8]) -> Result<Self> {
        require_len(bytes, 4)?;
        Ok(Self {
            address: u32::from_be_bytes(bytes[0..4].try_into().unwrap()),
            data: bytes[4..].to_vec(),
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WriteMemoryAck {
    pub address: u32,
}

impl GvcpPayload for WriteMemoryAck {
    const ACK_COMMAND: Command = Command::WriteMemoryAck;
    fn encode(&self) -> Vec<u8> {
        self.address.to_be_bytes().to_vec()
    }
    fn decode(bytes: &[u8]) -> Result<Self> {
        require_len(bytes, 4)?;
        Ok(Self {
            address: u32::from_be_bytes(bytes[0..4].try_into().unwrap()),
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PendingAck {
    pub timeout_ms: u32,
}

impl GvcpPayload for PendingAck {
    const ACK_COMMAND: Command = Command::PendingAck;
    fn encode(&self) -> Vec<u8> {
        self.timeout_ms.to_be_bytes().to_vec()
    }
    fn decode(bytes: &[u8]) -> Result<Self> {
        require_len(bytes, 4)?;
        Ok(Self {
            timeout_ms: u32::from_be_bytes(bytes[0..4].try_into().unwrap()),
        })
    }
}

/// A `PACKET_RESEND_CMD` request, standard (16-bit frame id) or extended (64-bit frame id).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PacketResend {
    Standard {
        frame_id: u32,
        /// Low 24 bits significant.
        first_block: u32,
        last_block: u32,
    },
    Extended {
        frame_id: u64,
        first_block: u32,
        last_block: u32,
    },
}

impl PacketResend {
    pub const ACK_COMMAND: Command = Command::PacketResendCmd;

    pub fn is_extended(&self) -> bool {
        matches!(self, PacketResend::Extended { .. })
    }

    pub fn encode(&self) -> Vec<u8> {
        match *self {
            PacketResend::Standard {
                frame_id,
                first_block,
                last_block,
            } => {
                let mut buf = Vec::with_capacity(12);
                buf.extend_from_slice(&frame_id.to_be_bytes());
                buf.extend_from_slice(&(first_block & 0x00ff_ffff).to_be_bytes());
                buf.extend_from_slice(&(last_block & 0x00ff_ffff).to_be_bytes());
                buf
            }
            PacketResend::Extended {
                frame_id,
                first_block,
                last_block,
            } => {
                let mut buf = Vec::with_capacity(20);
                buf.extend_from_slice(&0u32.to_be_bytes());
                buf.extend_from_slice(&first_block.to_be_bytes());
                buf.extend_from_slice(&last_block.to_be_bytes());
                buf.extend_from_slice(&frame_id.to_be_bytes());
                buf
            }
        }
    }

    pub fn decode(bytes: &[u8], extended: bool) -> Result<Self> {
        if extended {
            require_len(bytes, 20)?;
            Ok(PacketResend::Extended {
                first_block: u32::from_be_bytes(bytes[4..8].try_into().unwrap()),
                last_block: u32::from_be_bytes(bytes[8..12].try_into().unwrap()),
                frame_id: u64::from_be_bytes(bytes[12..20].try_into().unwrap()),
            })
        } else {
            require_len(bytes, 12)?;
            Ok(PacketResend::Standard {
                frame_id: u32::from_be_bytes(bytes[0..4].try_into().unwrap()),
                first_block: u32::from_be_bytes(bytes[4..8].try_into().unwrap()) & 0x00ff_ffff,
                last_block: u32::from_be_bytes(bytes[8..12].try_into().unwrap()) & 0x00ff_ffff,
            })
        }
    }
}

/// The `FORCEIP_CMD` payload: the device with MAC `mac` takes `ip`, `subnet_mask` and `gateway`
/// as its current (not persistent) configuration. It is sent as a broadcast, so it reaches a
/// device whose address isn't reachable by unicast. An `ip` of `0.0.0.0` asks the device to
/// restart its IP configuration (persistent, DHCP, then link-local) instead.
///
/// 56 bytes: the MAC at offset 2, the address at 20, the mask at 36 and the gateway at 52, each
/// in the low bytes of a 16-byte field (as in Aravis's `arv_gvcp_packet_new_force_ip_cmd`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ForceIpCmd {
    pub mac: MacAddress,
    pub ip: Ipv4Addr,
    pub subnet_mask: Ipv4Addr,
    pub gateway: Ipv4Addr,
}

impl ForceIpCmd {
    pub const SIZE: usize = 56;
}

impl GvcpPayload for ForceIpCmd {
    const ACK_COMMAND: Command = Command::ForceIpAck;
    fn encode(&self) -> Vec<u8> {
        let mut buf = vec![0u8; Self::SIZE];
        buf[2..8].copy_from_slice(&self.mac.octets());
        buf[20..24].copy_from_slice(&self.ip.octets());
        buf[36..40].copy_from_slice(&self.subnet_mask.octets());
        buf[52..56].copy_from_slice(&self.gateway.octets());
        buf
    }
    fn decode(bytes: &[u8]) -> Result<Self> {
        require_len(bytes, Self::SIZE)?;
        let ip_at =
            |at: usize| Ipv4Addr::new(bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]);
        let mut mac = [0u8; 6];
        mac.copy_from_slice(&bytes[2..8]);
        Ok(Self {
            mac: MacAddress::new(mac),
            ip: ip_at(20),
            subnet_mask: ip_at(36),
            gateway: ip_at(52),
        })
    }
}

/// The 248-byte bootstrap-register mirror carried in a `DISCOVERY_ACK` payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveryAck(pub [u8; offset::DISCOVERY_DATA_SIZE]);

impl DiscoveryAck {
    fn view(&self) -> BootstrapView<'_> {
        BootstrapView(&self.0)
    }

    pub fn manufacturer(&self) -> String {
        self.view().manufacturer()
    }

    pub fn model(&self) -> String {
        self.view().model()
    }

    pub fn version(&self) -> String {
        self.view().version()
    }

    pub fn serial(&self) -> String {
        self.view().serial()
    }

    pub fn mac(&self) -> MacAddress {
        self.view().mac_address()
    }

    pub fn current_ip(&self) -> Ipv4Addr {
        self.view().current_ip()
    }

    pub fn current_subnet_mask(&self) -> Ipv4Addr {
        self.view().current_subnet_mask()
    }

    pub fn current_gateway(&self) -> Ipv4Addr {
        self.view().current_gateway()
    }
}

impl GvcpPayload for DiscoveryAck {
    const ACK_COMMAND: Command = Command::DiscoveryAck;
    fn encode(&self) -> Vec<u8> {
        self.0.to_vec()
    }
    fn decode(bytes: &[u8]) -> Result<Self> {
        require_len(bytes, offset::DISCOVERY_DATA_SIZE)?;
        let mut buf = [0u8; offset::DISCOVERY_DATA_SIZE];
        buf.copy_from_slice(&bytes[..offset::DISCOVERY_DATA_SIZE]);
        Ok(Self(buf))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn force_ip_round_trip_and_layout() {
        let cmd = ForceIpCmd {
            mac: MacAddress::new([0x02, 0xca, 0xfe, 0xaf, 0xfe, 0x31]),
            ip: Ipv4Addr::new(169, 254, 14, 105),
            subnet_mask: Ipv4Addr::new(255, 255, 0, 0),
            gateway: Ipv4Addr::UNSPECIFIED,
        };
        let bytes = cmd.encode();
        assert_eq!(bytes.len(), ForceIpCmd::SIZE);
        assert_eq!(&bytes[2..8], &[0x02, 0xca, 0xfe, 0xaf, 0xfe, 0x31]);
        assert_eq!(&bytes[20..24], &[169, 254, 14, 105]);
        assert_eq!(&bytes[36..40], &[255, 255, 0, 0]);
        assert_eq!(ForceIpCmd::decode(&bytes).unwrap(), cmd);
    }

    #[test]
    fn truncated_force_ip_is_an_error_not_a_panic() {
        let bytes = ForceIpCmd {
            mac: MacAddress::new([1, 2, 3, 4, 5, 6]),
            ip: Ipv4Addr::LOCALHOST,
            subnet_mask: Ipv4Addr::BROADCAST,
            gateway: Ipv4Addr::UNSPECIFIED,
        }
        .encode();
        for len in 0..ForceIpCmd::SIZE {
            assert!(ForceIpCmd::decode(&bytes[..len]).is_err());
        }
    }

    #[test]
    fn read_register_round_trip() {
        let cmd = ReadRegisterCmd { address: 0xa00 };
        assert_eq!(ReadRegisterCmd::decode(&cmd.encode()).unwrap(), cmd);
        let ack = ReadRegisterAck { value: 3 };
        assert_eq!(ReadRegisterAck::decode(&ack.encode()).unwrap(), ack);
    }

    #[test]
    fn write_register_round_trip() {
        let cmd = WriteRegisterCmd {
            address: 0xa00,
            value: 1,
        };
        assert_eq!(WriteRegisterCmd::decode(&cmd.encode()).unwrap(), cmd);
        let ack = WriteRegisterAck { data_index: 0 };
        assert_eq!(WriteRegisterAck::decode(&ack.encode()).unwrap(), ack);
    }

    #[test]
    fn read_memory_round_trip() {
        let cmd = ReadMemoryCmd {
            address: 0x200,
            size: 512,
        };
        assert_eq!(ReadMemoryCmd::decode(&cmd.encode()).unwrap(), cmd);
        let ack = ReadMemoryAck {
            address: 0x200,
            data: vec![1, 2, 3, 4],
        };
        assert_eq!(ReadMemoryAck::decode(&ack.encode()).unwrap(), ack);
    }

    #[test]
    fn write_memory_round_trip() {
        let cmd = WriteMemoryCmd {
            address: 0x200,
            data: vec![9, 9, 9],
        };
        assert_eq!(WriteMemoryCmd::decode(&cmd.encode()).unwrap(), cmd);
        let ack = WriteMemoryAck { address: 0x200 };
        assert_eq!(WriteMemoryAck::decode(&ack.encode()).unwrap(), ack);
    }

    #[test]
    fn pending_ack_round_trip() {
        let ack = PendingAck { timeout_ms: 1000 };
        assert_eq!(PendingAck::decode(&ack.encode()).unwrap(), ack);
    }

    #[test]
    fn packet_resend_round_trip_standard_and_extended() {
        let std_resend = PacketResend::Standard {
            frame_id: 7,
            first_block: 3,
            last_block: 9,
        };
        let bytes = std_resend.encode();
        assert_eq!(bytes.len(), 12);
        assert_eq!(PacketResend::decode(&bytes, false).unwrap(), std_resend);

        let ext_resend = PacketResend::Extended {
            frame_id: 0x1_0000_0007,
            first_block: 3,
            last_block: 9,
        };
        let bytes = ext_resend.encode();
        assert_eq!(bytes.len(), 20);
        assert_eq!(PacketResend::decode(&bytes, true).unwrap(), ext_resend);
    }

    #[test]
    fn discovery_ack_exposes_bootstrap_fields() {
        let mut raw = [0u8; offset::DISCOVERY_DATA_SIZE];
        let model = b"C5-2040-GigE";
        raw[offset::MODEL_NAME as usize..offset::MODEL_NAME as usize + model.len()]
            .copy_from_slice(model);
        let ack = DiscoveryAck::decode(&raw).unwrap();
        assert_eq!(ack.model(), "C5-2040-GigE");
    }

    #[test]
    fn truncated_payloads_error_instead_of_panicking() {
        assert!(matches!(
            ReadRegisterAck::decode(&[0, 1]),
            Err(Error::Truncated { need: 4, got: 2 })
        ));
        assert!(matches!(
            PacketResend::decode(&[0u8; 4], false),
            Err(Error::Truncated { need: 12, got: 4 })
        ));
    }
}
