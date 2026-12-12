//! Minimal Bonjour (DNS-SD) service registration through mDNSResponder.
//!
//! The registration lives as long as the [`Registration`] (and therefore the
//! `DNSServiceRef`) does; mDNSResponder keeps advertising it until the ref is
//! deallocated.

use std::ffi::{c_void, CString};
use std::io;
use std::os::raw::c_char;
use std::ptr;

type DNSServiceRef = *mut c_void;

type RegisterReply = extern "C" fn(
    DNSServiceRef,
    u32,
    i32,
    *const c_char,
    *const c_char,
    *const c_char,
    *mut c_void,
);

unsafe extern "C" {
    fn DNSServiceRegister(
        sd: *mut DNSServiceRef,
        flags: u32,
        iface: u32,
        name: *const c_char,
        regtype: *const c_char,
        domain: *const c_char,
        host: *const c_char,
        port_be: u16,
        txtlen: u16,
        txt: *const c_void,
        cb: Option<RegisterReply>,
        ctx: *mut c_void,
    ) -> i32;
    fn DNSServiceRefDeallocate(sd: DNSServiceRef);
}

extern "C" fn on_register(
    _: DNSServiceRef,
    _: u32,
    err: i32,
    _: *const c_char,
    _: *const c_char,
    _: *const c_char,
    _: *mut c_void,
) {
    if err != 0 {
        log::warn!("Bonjour service registration failed: {err}");
    }
}

/// Encode DNS-SD TXT record data: each entry is a length byte followed by
/// `key=value` bytes.
fn txt_record(txt: &[(&str, &str)]) -> io::Result<Vec<u8>> {
    let mut out = Vec::new();
    for (key, value) in txt {
        let entry = format!("{key}={value}");
        if entry.len() > u8::MAX as usize {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("TXT entry is {} bytes, at most 255 allowed", entry.len()),
            ));
        }
        out.push(entry.len() as u8);
        out.extend_from_slice(entry.as_bytes());
    }
    Ok(out)
}

/// A registered Bonjour service. Dropping it unregisters the service.
pub struct Registration {
    sd: DNSServiceRef,
}

// SAFETY: the ref is only used through dns_sd, which is thread-safe for
// separate refs, and moving it to another thread is fine as long as it is
// deallocated once.
unsafe impl Send for Registration {}

impl Drop for Registration {
    fn drop(&mut self) {
        if !self.sd.is_null() {
            // SAFETY: `sd` is a live ref owned by this struct and is freed once.
            unsafe { DNSServiceRefDeallocate(self.sd) };
        }
    }
}

/// Register `name`.`regtype` on all interfaces, served on `port`, with `txt`
/// entries. mDNSResponder keeps the service advertised as long as the returned
/// [`Registration`] is alive.
pub fn register(
    name: &str,
    regtype: &str,
    port: u16,
    txt: &[(&str, &str)],
) -> io::Result<Registration> {
    let name = CString::new(name)?;
    let regtype = CString::new(regtype)?;
    let txt = txt_record(txt)?;
    let txt_ptr = if txt.is_empty() {
        ptr::null()
    } else {
        txt.as_ptr().cast()
    };

    let mut sd: DNSServiceRef = ptr::null_mut();
    // SAFETY: every pointer stays valid for the duration of the call; `sd` is
    // an out-parameter. On success it is owned by the returned `Registration`.
    let err = unsafe {
        DNSServiceRegister(
            &mut sd,
            0,
            0,
            name.as_ptr(),
            regtype.as_ptr(),
            ptr::null(),
            ptr::null(),
            port.to_be(),
            txt.len() as u16,
            txt_ptr,
            Some(on_register),
            ptr::null_mut(),
        )
    };
    if err != 0 {
        return Err(io::Error::other(format!(
            "DNSServiceRegister failed: {err}"
        )));
    }
    Ok(Registration { sd })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_record() {
        assert_eq!(txt_record(&[]).unwrap(), Vec::<u8>::new());
    }

    #[test]
    fn encodes_length_prefixed_entries() {
        let bytes = txt_record(&[("a", "b"), ("key", "value")]).unwrap();
        assert_eq!(bytes, b"\x03a=b\x09key=value");
    }

    #[test]
    fn accepts_255_byte_entry() {
        let key = "a".repeat(250);
        let bytes = txt_record(&[(key.as_str(), "bbbb")]).unwrap();
        assert_eq!(bytes.len(), 256);
        assert_eq!(bytes[0], 255);
    }

    #[test]
    fn rejects_entry_over_255_bytes() {
        let key = "a".repeat(251);
        let err = txt_record(&[(key.as_str(), "bbbbb")]).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }
}
