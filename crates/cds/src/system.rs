//! Facts about this Mac: its name and its LAN addresses.

use std::ffi::CStr;
use std::net::Ipv4Addr;
use std::process::Command;

/// The name set in System Settings → General → Sharing, cut to what a pairing URI takes.
pub fn computer_name() -> String {
    let out = Command::new("/usr/sbin/scutil").args(["--get", "ComputerName"]).output();
    let name = out.ok().filter(|o| o.status.success()).map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string());
    let name = name.filter(|n| !n.is_empty()).unwrap_or_else(|| "Mac".into());
    truncate(&name, cds_proto::MAX_NAME_LEN)
}

fn truncate(s: &str, max: usize) -> String {
    let mut end = s.len().min(max);
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].chars().filter(|c| !c.is_control()).collect()
}

/// IPv4 addresses of interfaces that are up, Wi-Fi/Ethernet (`en*`) first; no loopback,
/// link-local, VPN tunnels or AWDL.
pub fn lan_addrs() -> Vec<Ipv4Addr> {
    let mut found: Vec<(bool, Ipv4Addr)> = Vec::new();
    let mut ifap: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: getifaddrs fills a list we only read, then free with freeifaddrs.
    unsafe {
        if libc::getifaddrs(&mut ifap) != 0 {
            return Vec::new();
        }
        let mut cur = ifap;
        while let Some(ifa) = cur.as_ref() {
            cur = ifa.ifa_next;
            let flags = ifa.ifa_flags as i32;
            if ifa.ifa_addr.is_null()
                || i32::from((*ifa.ifa_addr).sa_family) != libc::AF_INET
                || flags & libc::IFF_UP == 0
                || flags & libc::IFF_RUNNING == 0
                || flags & libc::IFF_LOOPBACK != 0
            {
                continue;
            }
            let name = CStr::from_ptr(ifa.ifa_name).to_string_lossy();
            if ["utun", "awdl", "llw", "ipsec", "ppp"].iter().any(|p| name.starts_with(p)) {
                continue;
            }
            let sin = &*(ifa.ifa_addr as *const libc::sockaddr_in);
            let ip = Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr));
            if !ip.is_link_local() && !found.iter().any(|(_, a)| *a == ip) {
                found.push((name.starts_with("en"), ip));
            }
        }
        libc::freeifaddrs(ifap);
    }
    found.sort_by_key(|(en, _)| !en);
    found.into_iter().map(|(_, ip)| ip).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncate_keeps_whole_characters() {
        assert_eq!(truncate("Ana’s MacBook", 5), "Ana");
        assert_eq!(truncate("Ana’s MacBook", 6), "Ana’");
        assert_eq!(truncate("a\u{7}b", 10), "ab");
    }
}
