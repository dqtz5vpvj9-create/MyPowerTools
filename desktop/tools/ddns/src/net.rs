use std::net::Ipv4Addr;
use std::str::FromStr;

use anyhow::{Result, bail};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AdapterAddress {
    pub ip: Ipv4Addr,
    pub is_well_known: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NetworkAdapter {
    pub name: String,
    pub description: String,
    pub is_up: bool,
    pub interface_index: u32,
    pub addresses: Vec<AdapterAddress>,
}

pub trait AdapterProvider: Send + Sync {
    fn list_adapters(&self) -> Result<Vec<NetworkAdapter>>;
}

pub struct SystemAdapterProvider;

impl AdapterProvider for SystemAdapterProvider {
    fn list_adapters(&self) -> Result<Vec<NetworkAdapter>> {
        platform_list_adapters()
    }
}

/// Validates a dotted-decimal IPv4 address with strict legacy parity:
/// rejects invalid octets (`999.1.2.3`), shorthand (`127.1`), IPv6 (`::1`), empty strings, and text.
pub fn parse_strict_ipv4(candidate: &str) -> Result<Ipv4Addr> {
    let trimmed = candidate.trim();
    if !is_dotted_quad_shape(trimmed) {
        bail!("Invalid IPv4 address: {candidate}");
    }
    Ipv4Addr::from_str(trimmed).map_err(|_| anyhow::anyhow!("Invalid IPv4 address: {candidate}"))
}

fn is_dotted_quad_shape(s: &str) -> bool {
    let mut parts = s.split('.');
    let mut count = 0;
    for part in &mut parts {
        count += 1;
        if count > 4
            || part.is_empty()
            || part.len() > 3
            || !part.bytes().all(|b| b.is_ascii_digit())
        {
            return false;
        }
    }
    count == 4
}

pub fn is_usable_adapter_ipv4(ip: Ipv4Addr, is_well_known: bool) -> bool {
    if is_well_known {
        return false;
    }
    let octets = ip.octets();
    if octets[0] == 169 && octets[1] == 254 {
        return false;
    }
    if ip.is_loopback() || ip.is_unspecified() {
        return false;
    }
    true
}

pub fn select_adapter_ipv4(
    adapters: &[NetworkAdapter],
    description_filter: &str,
) -> Result<String> {
    let needle = description_filter.trim();
    if needle.is_empty() {
        bail!("ipSource 'adapter' requires adapterDescription in ddns-config.json.");
    }
    let needle_lower = needle.to_ascii_lowercase();

    for adapter in adapters {
        if !adapter.is_up {
            continue;
        }
        let matches = adapter
            .description
            .to_ascii_lowercase()
            .contains(&needle_lower)
            || adapter.name.to_ascii_lowercase().contains(&needle_lower);
        if !matches {
            continue;
        }
        for addr in &adapter.addresses {
            if is_usable_adapter_ipv4(addr.ip, addr.is_well_known) {
                return Ok(addr.ip.to_string());
            }
        }
    }

    bail!(
        "No IPv4 address found on adapter matching '*{needle}*'. Run ipconfig /all to check adapter names."
    )
}

#[cfg(windows)]
fn platform_list_adapters() -> Result<Vec<NetworkAdapter>> {
    use std::ffi::c_void;
    use std::ptr;

    const AF_INET: u16 = 2;
    const AF_UNSPEC: u32 = 0;
    const GAA_FLAG_INCLUDE_PREFIX: u32 = 0x0010;
    const ERROR_BUFFER_OVERFLOW: u32 = 111;
    const ERROR_SUCCESS: u32 = 0;
    const IF_OPER_STATUS_UP: u32 = 1;
    const IP_PREFIX_ORIGIN_WELL_KNOWN: i32 = 4;

    #[repr(C)]
    struct SockAddr {
        sa_family: u16,
        sa_data: [u8; 14],
    }

    #[repr(C)]
    struct SocketAddress {
        lp_sockaddr: *mut SockAddr,
        i_sockaddr_length: i32,
    }

    #[repr(C)]
    struct IpAdapterUnicastAddress {
        length: u32,
        flags: u32,
        next: *mut IpAdapterUnicastAddress,
        address: SocketAddress,
        prefix_origin: i32,
    }

    #[repr(C)]
    struct IpAdapterAddressesPrefix {
        length: u32,
        if_index: u32,
        next: *mut IpAdapterAddressesPrefix,
        adapter_name: *mut u8,
        first_unicast_address: *mut IpAdapterUnicastAddress,
        first_anycast_address: *mut c_void,
        first_multicast_address: *mut c_void,
        first_dns_server_address: *mut c_void,
        dns_suffix: *mut u16,
        description: *mut u16,
        friendly_name: *mut u16,
        physical_address: [u8; 8],
        physical_address_length: u32,
        flags: u32,
        mtu: u32,
        if_type: u32,
        oper_status: u32,
    }

    #[link(name = "iphlpapi")]
    unsafe extern "system" {
        fn GetAdaptersAddresses(
            family: u32,
            flags: u32,
            reserved: *mut c_void,
            adapter_addresses: *mut IpAdapterAddressesPrefix,
            size_pointer: *mut u32,
        ) -> u32;
    }

    unsafe fn wide_ptr_to_string(ptr: *const u16) -> String {
        if ptr.is_null() {
            return String::new();
        }
        let mut len = 0usize;
        while unsafe { *ptr.add(len) } != 0 {
            len += 1;
            if len > 4096 {
                break;
            }
        }
        let slice = unsafe { std::slice::from_raw_parts(ptr, len) };
        String::from_utf16_lossy(slice)
    }

    let mut size: u32 = 16 * 1024;
    let mut buffer = vec![0u64; (size as usize).div_ceil(8)];
    for _ in 0..4 {
        let ret = unsafe {
            GetAdaptersAddresses(
                AF_UNSPEC,
                GAA_FLAG_INCLUDE_PREFIX,
                ptr::null_mut(),
                buffer.as_mut_ptr().cast::<IpAdapterAddressesPrefix>(),
                &mut size,
            )
        };
        if ret == ERROR_SUCCESS {
            let mut result = Vec::new();
            let mut current = buffer.as_ptr().cast::<IpAdapterAddressesPrefix>();
            while !current.is_null() {
                let entry = unsafe { &*current };
                let description = unsafe { wide_ptr_to_string(entry.description) };
                let friendly = unsafe { wide_ptr_to_string(entry.friendly_name) };
                let mut addresses = Vec::new();
                let mut uni = entry.first_unicast_address;
                while !uni.is_null() {
                    let u = unsafe { &*uni };
                    if !u.address.lp_sockaddr.is_null()
                        && u.address.i_sockaddr_length >= std::mem::size_of::<SockAddr>() as i32
                    {
                        let sa = unsafe { &*u.address.lp_sockaddr };
                        if sa.sa_family == AF_INET {
                            let ip = Ipv4Addr::new(
                                sa.sa_data[2],
                                sa.sa_data[3],
                                sa.sa_data[4],
                                sa.sa_data[5],
                            );
                            addresses.push(AdapterAddress {
                                ip,
                                is_well_known: u.prefix_origin == IP_PREFIX_ORIGIN_WELL_KNOWN,
                            });
                        }
                    }
                    uni = u.next;
                }
                result.push(NetworkAdapter {
                    name: friendly,
                    description,
                    is_up: entry.oper_status == IF_OPER_STATUS_UP,
                    interface_index: entry.if_index,
                    addresses,
                });
                current = entry.next;
            }
            return Ok(result);
        }
        if ret == ERROR_BUFFER_OVERFLOW {
            buffer.resize((size as usize).div_ceil(8), 0);
            continue;
        }
        anyhow::bail!("GetAdaptersAddresses failed with Win32 error {ret}.");
    }

    anyhow::bail!("GetAdaptersAddresses kept overflowing buffer.")
}

#[cfg(unix)]
fn platform_list_adapters() -> Result<Vec<NetworkAdapter>> {
    use std::collections::BTreeMap;
    use std::ffi::{CStr, c_char, c_int, c_uint, c_void};
    use std::ptr;

    #[cfg(any(target_os = "macos", target_os = "ios", target_os = "freebsd"))]
    const AF_INET: u8 = 2;
    #[cfg(not(any(target_os = "macos", target_os = "ios", target_os = "freebsd")))]
    const AF_INET: u16 = 2;
    const IFF_UP: c_uint = 0x1;

    #[repr(C)]
    struct IfAddrs {
        ifa_next: *mut IfAddrs,
        ifa_name: *mut c_char,
        ifa_flags: c_uint,
        ifa_addr: *mut c_void,
        ifa_netmask: *mut c_void,
        ifa_dstaddr: *mut c_void,
        ifa_data: *mut c_void,
    }

    unsafe extern "C" {
        fn getifaddrs(ifap: *mut *mut IfAddrs) -> c_int;
        fn freeifaddrs(ifa: *mut IfAddrs);
    }

    let mut head: *mut IfAddrs = ptr::null_mut();
    if unsafe { getifaddrs(&mut head) } != 0 {
        anyhow::bail!("getifaddrs failed: {}", std::io::Error::last_os_error());
    }

    let mut by_name: BTreeMap<String, NetworkAdapter> = BTreeMap::new();
    let mut current = head;
    while !current.is_null() {
        let entry = unsafe { &*current };
        if !entry.ifa_name.is_null() {
            let name = unsafe { CStr::from_ptr(entry.ifa_name) }
                .to_string_lossy()
                .into_owned();
            let adapter = by_name
                .entry(name.clone())
                .or_insert_with(|| NetworkAdapter {
                    name: name.clone(),
                    description: name,
                    is_up: (entry.ifa_flags & IFF_UP) != 0,
                    interface_index: 0,
                    addresses: Vec::new(),
                });
            adapter.is_up |= (entry.ifa_flags & IFF_UP) != 0;
            if !entry.ifa_addr.is_null() {
                #[cfg(any(target_os = "macos", target_os = "ios", target_os = "freebsd"))]
                let is_ipv4 = unsafe { *(entry.ifa_addr as *const u8).add(1) } == AF_INET;
                #[cfg(not(any(target_os = "macos", target_os = "ios", target_os = "freebsd")))]
                let is_ipv4 = unsafe { *(entry.ifa_addr as *const u16) } == AF_INET;

                if is_ipv4 {
                    let bytes =
                        unsafe { std::slice::from_raw_parts(entry.ifa_addr as *const u8, 8) };
                    let ip = Ipv4Addr::new(bytes[4], bytes[5], bytes[6], bytes[7]);
                    adapter.addresses.push(AdapterAddress {
                        ip,
                        is_well_known: false,
                    });
                }
            }
        }
        current = entry.ifa_next;
    }

    unsafe { freeifaddrs(head) };
    Ok(by_name.into_values().collect())
}

#[cfg(not(any(windows, unix)))]
fn platform_list_adapters() -> Result<Vec<NetworkAdapter>> {
    anyhow::bail!("Adapter IPv4 discovery is not supported on this platform.")
}
