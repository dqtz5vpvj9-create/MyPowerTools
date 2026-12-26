//! Tailnet boundary rules for the control listener and connection-code codec.
//!
//! Only Tailscale IPv4 (`100.64.0.0/10`) and IPv6 (`fd7a:115c:a1e0::/48`) literal addresses
//! are allowed. Wildcards, public addresses, ordinary LAN addresses, host names, and (unless a
//! test explicitly constructs a loopback transport) loopback are all refused.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

/// Returns `true` when `address` belongs to Tailscale's CGNAT IPv4 range (`100.64.0.0/10`)
/// or ULA IPv6 prefix (`fd7a:115c:a1e0::/48`). IPv4-mapped IPv6 addresses are unwrapped first.
pub fn is_tailnet(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(v4) => is_tailnet_v4(v4),
        IpAddr::V6(v6) => {
            if let Some(mapped) = v6.to_ipv4_mapped() {
                return is_tailnet_v4(mapped);
            }
            is_tailnet_v6(v6)
        }
    }
}

fn is_tailnet_v4(v4: Ipv4Addr) -> bool {
    let octets = v4.octets();
    octets[0] == 100 && (octets[1] & 0xC0) == 64
}

fn is_tailnet_v6(v6: Ipv6Addr) -> bool {
    let bytes = v6.octets();
    bytes[0] == 0xFD
        && bytes[1] == 0x7A
        && bytes[2] == 0x11
        && bytes[3] == 0x5C
        && bytes[4] == 0xA1
        && bytes[5] == 0xE0
}

/// Returns `true` if `address` is loopback (including IPv4-mapped IPv6 loopback).
pub fn is_loopback(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(v4) => v4.is_loopback(),
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(v6.is_loopback(), |m| m.is_loopback()),
    }
}

/// Peer gate evaluated before dispatching any HTTP request.
///
/// `allow_loopback_peers` is a constructor-only switch for tests; no preference, command
/// argument, manifest field, or HTTP parameter can enable it in production.
pub fn is_peer_allowed(remote: IpAddr, allow_loopback_peers: bool) -> bool {
    if is_tailnet(remote) {
        return true;
    }
    allow_loopback_peers && is_loopback(remote)
}

/// Parses a literal Tailscale address. Rejects wildcards, host names, LAN, public, and loopback.
pub fn try_parse_tailnet(text: &str) -> Option<IpAddr> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    if matches!(trimmed, "0.0.0.0" | "::" | "*" | "+" | "any") {
        return None;
    }
    let parsed: IpAddr = trimmed.parse().ok()?;
    if is_tailnet(parsed) {
        Some(parsed)
    } else {
        None
    }
}

/// Formats `http://<ip>:<port>` (bracketed for IPv6).
pub fn format_endpoint(address: IpAddr, port: u16) -> String {
    match address {
        IpAddr::V4(v4) => format!("http://{v4}:{port}"),
        IpAddr::V6(v6) => format!("http://[{v6}]:{port}"),
    }
}

/// Returns all Tailscale addresses currently assigned to this machine, IPv4 first, deduplicated,
/// without performing any network probe.
pub fn local_addresses() -> Vec<IpAddr> {
    let mut addresses = discover_local_addresses();
    addresses.retain(|ip| is_tailnet(*ip));
    addresses.sort_by_key(|ip| match ip {
        IpAddr::V4(v4) => (0u8, v4.to_string()),
        IpAddr::V6(v6) => (1u8, v6.to_string()),
    });
    addresses.dedup();
    addresses
}

#[cfg(target_os = "windows")]
fn discover_local_addresses() -> Vec<IpAddr> {
    // Windows Vista+ MIB_UNICASTIPADDRESS_ROW / GetUnicastIpAddressTable in iphlpapi.dll.
    const AF_UNSPEC: u16 = 0;
    const AF_INET: u16 = 2;
    const AF_INET6: u16 = 23;
    const IP_DAD_STATE_PREFERRED: i32 = 4;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct SockaddrInet {
        data: [u8; 28],
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct MibUnicastIpAddressRow {
        address: SockaddrInet,
        _pad0: u32,
        interface_luid: u64,
        interface_index: u32,
        prefix_origin: i32,
        suffix_origin: i32,
        valid_lifetime: u32,
        preferred_lifetime: u32,
        on_link_prefix_length: u8,
        skip_as_source: u8,
        _pad1: u16,
        dad_state: i32,
        scope_id: u32,
        creation_timestamp: i64,
    }

    const _: () = assert!(core::mem::size_of::<MibUnicastIpAddressRow>() == 80);

    #[repr(C)]
    struct MibUnicastIpAddressTable {
        num_entries: u32,
        _pad: u32,
        table: [MibUnicastIpAddressRow; 1],
    }

    #[link(name = "iphlpapi")]
    unsafe extern "system" {
        fn GetUnicastIpAddressTable(
            family: u16,
            table: *mut *mut MibUnicastIpAddressTable,
        ) -> u32;
        fn FreeMibTable(memory: *mut core::ffi::c_void);
    }

    let mut table_ptr: *mut MibUnicastIpAddressTable = core::ptr::null_mut();
    let status = unsafe { GetUnicastIpAddressTable(AF_UNSPEC, &mut table_ptr) };
    if status != 0 || table_ptr.is_null() {
        return Vec::new();
    }

    let mut result = Vec::new();
    unsafe {
        let count = (*table_ptr).num_entries as usize;
        let rows = core::slice::from_raw_parts((*table_ptr).table.as_ptr(), count);
        for row in rows {
            if row.dad_state != IP_DAD_STATE_PREFERRED {
                continue;
            }
            let family = u16::from_ne_bytes([row.address.data[0], row.address.data[1]]);
            match family {
                AF_INET => {
                    let ip = Ipv4Addr::new(
                        row.address.data[4],
                        row.address.data[5],
                        row.address.data[6],
                        row.address.data[7],
                    );
                    result.push(IpAddr::V4(ip));
                }
                AF_INET6 => {
                    let mut octets = [0u8; 16];
                    octets.copy_from_slice(&row.address.data[8..24]);
                    result.push(IpAddr::V6(Ipv6Addr::from(octets)));
                }
                _ => {}
            }
        }
        FreeMibTable(table_ptr.cast());
    }
    result
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn discover_local_addresses() -> Vec<IpAddr> {
    const IFF_UP: u32 = 0x1;

    #[cfg(target_os = "macos")]
    const AF_INET: u8 = 2;
    #[cfg(target_os = "macos")]
    const AF_INET6: u8 = 30;
    #[cfg(target_os = "linux")]
    const AF_INET: u16 = 2;
    #[cfg(target_os = "linux")]
    const AF_INET6: u16 = 10;

    #[repr(C)]
    struct IfAddrs {
        ifa_next: *mut IfAddrs,
        ifa_name: *mut core::ffi::c_char,
        ifa_flags: u32,
        ifa_addr: *mut core::ffi::c_void,
    }

    unsafe extern "C" {
        fn getifaddrs(ifap: *mut *mut IfAddrs) -> i32;
        fn freeifaddrs(ifa: *mut IfAddrs);
    }

    let mut head: *mut IfAddrs = core::ptr::null_mut();
    if unsafe { getifaddrs(&mut head) } != 0 || head.is_null() {
        return Vec::new();
    }

    let mut result = Vec::new();
    unsafe {
        let mut cursor = head;
        while !cursor.is_null() {
            let entry = &*cursor;
            if (entry.ifa_flags & IFF_UP) != 0 && !entry.ifa_addr.is_null() {
                let raw = entry.ifa_addr.cast::<u8>();
                #[cfg(target_os = "macos")]
                {
                    let family = *raw.add(1);
                    if family == AF_INET {
                        let b = core::slice::from_raw_parts(raw.add(4), 4);
                        result.push(IpAddr::V4(Ipv4Addr::new(b[0], b[1], b[2], b[3])));
                    } else if family == AF_INET6 {
                        let b = core::slice::from_raw_parts(raw.add(8), 16);
                        let mut octets = [0u8; 16];
                        octets.copy_from_slice(b);
                        result.push(IpAddr::V6(Ipv6Addr::from(octets)));
                    }
                }
                #[cfg(target_os = "linux")]
                {
                    let family = u16::from_ne_bytes([*raw, *raw.add(1)]);
                    if family == AF_INET {
                        let b = core::slice::from_raw_parts(raw.add(4), 4);
                        result.push(IpAddr::V4(Ipv4Addr::new(b[0], b[1], b[2], b[3])));
                    } else if family == AF_INET6 {
                        let b = core::slice::from_raw_parts(raw.add(8), 16);
                        let mut octets = [0u8; 16];
                        octets.copy_from_slice(b);
                        result.push(IpAddr::V6(Ipv6Addr::from(octets)));
                    }
                }
            }
            cursor = entry.ifa_next;
        }
        freeifaddrs(head);
    }
    result
}

#[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
fn discover_local_addresses() -> Vec<IpAddr> {
    Vec::new()
}
