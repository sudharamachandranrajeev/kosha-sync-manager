//! Keys and sealing. Every key comes from the Brahma account's data key through HKDF, so every
//! device signed in to the same account derives the same keys and nothing extra needs storing.
//!
//! A sealed chunk is `1 | nonce (24) | XChaCha20-Poly1305(flag | body)`, with the chunk id as
//! associated data, so a chunk cannot be swapped for another. `flag` is 0 for stored bytes,
//! 1 for zstd. After opening, the plain bytes are hashed again and must give the chunk id.

use brahma_sync::crypto::derive_key;
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use zeroize::Zeroizing;

use crate::{Error, Result, hex};

const VERSION: u8 = 1;
const NONCE: usize = 24;
const TAG: usize = 16;
/// Bytes of a keyed BLAKE3 kept in ids: 128 bits.
const ID_BYTES: usize = 16;

pub struct Keys {
    id: Zeroizing<[u8; 32]>,
    row: Zeroizing<[u8; 32]>,
    seal: XChaCha20Poly1305,
}

impl Keys {
    pub fn new(data_key: &[u8; 32]) -> Keys {
        let seal = derive_key(data_key, "kosha/seal/v1", b"");
        Keys {
            id: derive_key(data_key, "kosha/chunk-id/v1", b""),
            row: derive_key(data_key, "kosha/row-id/v1", b""),
            seal: XChaCha20Poly1305::new(chacha20poly1305::Key::from_slice(&seal[..])),
        }
    }

    /// A chunk's id: a keyed hash of its plain bytes. Equal chunks get equal ids on every device
    /// of the account (so they are stored once), yet the id says nothing to anyone without the key.
    pub fn chunk_id(&self, plain: &[u8]) -> String {
        hex(&blake3::keyed_hash(&self.id, plain).as_bytes()[..ID_BYTES])
    }

    /// A file row's id, from the folder name and path, so the server cannot read paths from ids.
    pub fn row_id(&self, root: &str, path: &str) -> String {
        let mut h = blake3::Hasher::new_keyed(&self.row);
        h.update(root.as_bytes());
        h.update(&[0]);
        h.update(path.as_bytes());
        hex(&h.finalize().as_bytes()[..ID_BYTES])
    }

    pub fn seal(&self, id: &str, plain: &[u8]) -> Result<Vec<u8>> {
        let mut body = Vec::with_capacity(plain.len() + 1);
        let packed =
            zstd::bulk::compress(plain, 3).map_err(|e| Error::Message(format!("compress: {e}")))?;
        // Keep the compressed form only when it saves at least a sixteenth.
        if packed.len() + plain.len() / 16 < plain.len() {
            body.push(1);
            body.extend_from_slice(&packed);
        } else {
            body.push(0);
            body.extend_from_slice(plain);
        }
        let mut nonce = [0u8; NONCE];
        getrandom::fill(&mut nonce).map_err(|e| Error::Message(format!("random: {e}")))?;
        let ct = self
            .seal
            .encrypt(
                XNonce::from_slice(&nonce),
                Payload {
                    msg: &body,
                    aad: id.as_bytes(),
                },
            )
            .map_err(|_| Error::Message("encryption failed".into()))?;
        let mut out = Vec::with_capacity(1 + NONCE + ct.len());
        out.push(VERSION);
        out.extend_from_slice(&nonce);
        out.extend_from_slice(&ct);
        Ok(out)
    }

    pub fn open(&self, id: &str, sealed: &[u8]) -> Result<Vec<u8>> {
        if sealed.len() < 1 + NONCE + TAG + 1 || sealed[0] != VERSION {
            return Err(Error::Integrity(format!("chunk {id} is not a Kosha chunk")));
        }
        let body = self
            .seal
            .decrypt(
                XNonce::from_slice(&sealed[1..1 + NONCE]),
                Payload {
                    msg: &sealed[1 + NONCE..],
                    aad: id.as_bytes(),
                },
            )
            .map_err(|_| {
                Error::Integrity(format!(
                    "chunk {id} failed to decrypt (damaged, or another account's key)"
                ))
            })?;
        let plain = match body[0] {
            0 => body[1..].to_vec(),
            1 => {
                use std::io::Read;
                // Cap decompressed size (64 MiB) so a corrupt or hostile payload cannot OOM.
                const MAX_PLAIN: u64 = 64 * 1024 * 1024;
                let decoder = zstd::stream::read::Decoder::new(&body[1..])
                    .map_err(|e| Error::Integrity(format!("chunk {id}: {e}")))?;
                let mut out = Vec::new();
                decoder
                    .take(MAX_PLAIN + 1)
                    .read_to_end(&mut out)
                    .map_err(|e| Error::Integrity(format!("chunk {id}: {e}")))?;
                if out.len() as u64 > MAX_PLAIN {
                    return Err(Error::Integrity(format!(
                        "chunk {id}: decompressed size exceeds limit"
                    )));
                }
                out
            }
            f => return Err(Error::Integrity(format!("chunk {id}: unknown flag {f}"))),
        };
        if self.chunk_id(&plain) != id {
            return Err(Error::Integrity(format!(
                "chunk {id} does not match its id"
            )));
        }
        Ok(plain)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seal_open_round_trip_and_tamper_checks() {
        let k = Keys::new(&[7u8; 32]);
        let text = b"hello hello hello hello hello hello hello hello".repeat(100);
        let id = k.chunk_id(&text);
        assert_eq!(id, k.chunk_id(&text));
        let sealed = k.seal(&id, &text).unwrap();
        assert!(sealed.len() < text.len(), "repetitive text compresses");
        assert_eq!(k.open(&id, &sealed).unwrap(), text);

        let noise: Vec<u8> = (0..5000u32)
            .map(|i| (i.wrapping_mul(2654435761) >> 13) as u8)
            .collect();
        let nid = k.chunk_id(&noise);
        assert_eq!(k.open(&nid, &k.seal(&nid, &noise).unwrap()).unwrap(), noise);

        let mut bad = sealed.clone();
        let last = bad.len() - 1;
        bad[last] ^= 1;
        assert!(matches!(k.open(&id, &bad), Err(Error::Integrity(_))));
        // Same bytes under another chunk's id: refused.
        assert!(k.open(&nid, &sealed).is_err());
        // Another account cannot open it.
        assert!(Keys::new(&[8u8; 32]).open(&id, &sealed).is_err());
        // Row ids hide the path but are stable.
        assert_eq!(k.row_id("work", "a/b.txt"), k.row_id("work", "a/b.txt"));
        assert_ne!(k.row_id("work", "a/b.txt"), k.row_id("wor", "ka/b.txt"));
    }
}
