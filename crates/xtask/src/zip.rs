//! A minimal zip writer for APKs: stored or deflated entries, stored ones aligned (via the
//! 0xd935 extra field apksigner uses) so Android can mmap them in place.

/// Where to put an entry's data.
pub enum Method {
    Deflate,
    /// Stored, its data starting at a multiple of this many bytes.
    Store { align: usize },
}

pub struct Zip {
    pub bytes: Vec<u8>,
    central: Vec<u8>,
    entries: u16,
}

const ALIGNMENT_EXTRA_ID: u16 = 0xd935;
// 1980-01-01 00:00, so builds are reproducible.
const DOS_TIME: u16 = 0;
const DOS_DATE: u16 = (1 << 5) | 1;

fn put16(out: &mut Vec<u8>, v: u16) {
    out.extend(v.to_le_bytes());
}

fn put32(out: &mut Vec<u8>, v: u32) {
    out.extend(v.to_le_bytes());
}

pub fn crc32(data: &[u8]) -> u32 {
    let table: [u32; 256] = std::array::from_fn(|i| {
        (0..8).fold(i as u32, |c, _| if c & 1 != 0 { 0xedb8_8320 ^ (c >> 1) } else { c >> 1 })
    });
    !data.iter().fold(!0u32, |c, &b| table[((c ^ b as u32) & 0xff) as usize] ^ (c >> 8))
}

impl Zip {
    pub fn new() -> Zip {
        Zip { bytes: Vec::new(), central: Vec::new(), entries: 0 }
    }

    pub fn add(&mut self, name: &str, data: &[u8], method: Method) {
        let offset = self.bytes.len();
        let (code, body, extra) = match method {
            Method::Deflate => (8u16, miniz_oxide::deflate::compress_to_vec(data, 9), Vec::new()),
            Method::Store { align } => {
                // The extra field holds the alignment and zero padding: at least its 6-byte header.
                let unpadded = offset + 30 + name.len() + 6;
                let pad = (align - unpadded % align) % align;
                let mut extra = Vec::new();
                put16(&mut extra, ALIGNMENT_EXTRA_ID);
                put16(&mut extra, 2 + pad as u16);
                put16(&mut extra, align as u16);
                extra.resize(6 + pad, 0);
                (0, data.to_vec(), extra)
            }
        };
        let crc = crc32(data);
        let version = if code == 8 { 20 } else { 10 };
        // Local file header.
        let b = &mut self.bytes;
        put32(b, 0x0403_4b50);
        for v in [version, 0, code, DOS_TIME, DOS_DATE] {
            put16(b, v); // version needed, flags, method, time, date
        }
        for v in [crc, body.len() as u32, data.len() as u32] {
            put32(b, v);
        }
        put16(b, name.len() as u16);
        put16(b, extra.len() as u16);
        b.extend(name.as_bytes());
        b.extend(&extra);
        b.extend(&body);
        // Central directory entry.
        let c = &mut self.central;
        put32(c, 0x0201_4b50);
        for v in [version, version, 0, code, DOS_TIME, DOS_DATE] {
            put16(c, v); // made by, needed, flags, method, time, date
        }
        for v in [crc, body.len() as u32, data.len() as u32] {
            put32(c, v);
        }
        for v in [name.len() as u16, 0, 0, 0, 0] {
            put16(c, v); // name, extra, comment lengths, disk, internal attributes
        }
        put32(c, 0); // external attributes
        put32(c, offset as u32);
        c.extend(name.as_bytes());
        self.entries += 1;
    }

    /// Returns (file entries, central directory, end of central directory), the three parts
    /// APK signing hashes; the signing block goes between the first two.
    pub fn finish(self) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
        let mut eocd = Vec::new();
        put32(&mut eocd, 0x0605_4b50);
        for v in [0, 0, self.entries, self.entries] {
            put16(&mut eocd, v); // disk, central directory disk, entries here, entries
        }
        put32(&mut eocd, self.central.len() as u32);
        put32(&mut eocd, self.bytes.len() as u32);
        put16(&mut eocd, 0); // comment length
        (self.bytes, self.central, eocd)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc() {
        assert_eq!(crc32(b"123456789"), 0xcbf4_3926);
        assert_eq!(crc32(b""), 0);
    }

    #[test]
    fn alignment() {
        let mut z = Zip::new();
        z.add("a.xml", b"hello hello hello", Method::Deflate);
        z.add("lib/x.so", b"elf", Method::Store { align: 16384 });
        z.add("b", b"dex", Method::Store { align: 4 });
        let (entries, central, eocd) = z.finish();
        let so = entries.windows(3).position(|w| w == b"elf").unwrap();
        assert_eq!(so % 16384, 0);
        let dex = entries.windows(3).rposition(|w| w == b"dex").unwrap();
        assert_eq!(dex % 4, 0);
        assert_eq!(central.len(), 3 * 46 + "a.xml".len() + "lib/x.so".len() + 1);
        assert_eq!(eocd.len(), 22);
    }
}
