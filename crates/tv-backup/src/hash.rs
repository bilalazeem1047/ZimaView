//! SHA-256 through Windows CNG (BCrypt), so no extra crate is needed.

use std::io::{Read, Write};
use std::path::Path;
use windows_sys::Win32::Security::Cryptography::{
    BCryptCloseAlgorithmProvider, BCryptCreateHash, BCryptDestroyHash, BCryptFinishHash, BCryptHashData, BCryptOpenAlgorithmProvider,
    BCRYPT_SHA256_ALGORITHM,
};

/// A running SHA-256.
pub struct Sha256 {
    alg: *mut core::ffi::c_void,
    hash: *mut core::ffi::c_void,
}

impl Sha256 {
    pub fn new() -> anyhow::Result<Sha256> {
        let mut alg = std::ptr::null_mut();
        let mut hash = std::ptr::null_mut();
        unsafe {
            if BCryptOpenAlgorithmProvider(&mut alg, BCRYPT_SHA256_ALGORITHM, std::ptr::null(), 0) != 0 {
                anyhow::bail!("BCryptOpenAlgorithmProvider failed");
            }
            if BCryptCreateHash(alg, &mut hash, std::ptr::null_mut(), 0, std::ptr::null(), 0, 0) != 0 {
                BCryptCloseAlgorithmProvider(alg, 0);
                anyhow::bail!("BCryptCreateHash failed");
            }
        }
        Ok(Sha256 { alg, hash })
    }

    pub fn update(&mut self, data: &[u8]) -> anyhow::Result<()> {
        for chunk in data.chunks(1 << 30) {
            if unsafe { BCryptHashData(self.hash, chunk.as_ptr(), chunk.len() as u32, 0) } != 0 {
                anyhow::bail!("BCryptHashData failed");
            }
        }
        Ok(())
    }

    /// The digest as 64 lowercase hex characters.
    pub fn finish(self) -> anyhow::Result<String> {
        let mut out = [0u8; 32];
        if unsafe { BCryptFinishHash(self.hash, out.as_mut_ptr(), 32, 0) } != 0 {
            anyhow::bail!("BCryptFinishHash failed");
        }
        Ok(out.iter().map(|b| format!("{b:02x}")).collect())
    }
}

impl Drop for Sha256 {
    fn drop(&mut self) {
        unsafe {
            BCryptDestroyHash(self.hash);
            BCryptCloseAlgorithmProvider(self.alg, 0);
        }
    }
}

/// SHA-256 of a byte slice.
pub fn sha256_hex(data: &[u8]) -> anyhow::Result<String> {
    let mut h = Sha256::new()?;
    h.update(data)?;
    h.finish()
}

/// A writer that hashes everything written through it.
pub struct HashingWriter<W: Write> {
    inner: W,
    hash: Sha256,
    written: u64,
}

impl<W: Write> HashingWriter<W> {
    pub fn new(inner: W) -> anyhow::Result<Self> {
        Ok(HashingWriter { inner, hash: Sha256::new()?, written: 0 })
    }

    /// The inner writer, the hex digest and the byte count.
    pub fn finish(self) -> anyhow::Result<(W, String, u64)> {
        Ok((self.inner, self.hash.finish()?, self.written))
    }
}

impl<W: Write> Write for HashingWriter<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.hash.update(&buf[..n]).map_err(std::io::Error::other)?;
        self.written += n as u64;
        Ok(n)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

/// SHA-256 of a file.
pub fn hash_file(path: &Path) -> anyhow::Result<String> {
    let mut f = std::fs::File::open(path)?;
    let mut h = Sha256::new()?;
    let mut buf = vec![0u8; 256 << 10];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n])?;
    }
    h.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_vector() {
        assert_eq!(sha256_hex(b"abc").unwrap(), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
        assert_eq!(sha256_hex(b"").unwrap(), "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855");
    }

    #[test]
    fn writer_and_file_agree() {
        let d = std::env::temp_dir().join(format!("tvb-hash-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let p = d.join("a.bin");
        let mut w = HashingWriter::new(std::fs::File::create(&p).unwrap()).unwrap();
        w.write_all(b"ab").unwrap();
        w.write_all(b"c").unwrap();
        let (_, h, n) = w.finish().unwrap();
        assert_eq!(n, 3);
        assert_eq!(h, hash_file(&p).unwrap());
        assert_eq!(h, sha256_hex(b"abc").unwrap());
        let _ = std::fs::remove_dir_all(&d);
    }
}
