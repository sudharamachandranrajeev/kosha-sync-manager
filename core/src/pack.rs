//! Chunks, chunk references and packs.

use serde::{Deserialize, Serialize};

/// Content-defined chunk sizes. Files under `MIN_CHUNK` are one chunk.
pub const MIN_CHUNK: u32 = 1 << 20;
pub const AVG_CHUNK: u32 = 4 << 20;
pub const MAX_CHUNK: u32 = 16 << 20;
/// A pack is sent once it reaches this size.
pub const PACK_TARGET: usize = 64 << 20;
/// A file of more chunks than this keeps its chunk list in a sealed manifest chunk, so every
/// index row stays about a kilobyte (Brahma sends rows 200 to a batch, under 1.9 MB).
pub const INLINE_CHUNKS: usize = 8;

/// Where one sealed chunk lives: `[chunk id, pack id, offset, sealed length]`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChunkRef(pub String, pub String, pub u64, pub u32);

impl ChunkRef {
    pub fn id(&self) -> &str {
        &self.0
    }
    pub fn pack(&self) -> &str {
        &self.1
    }
    pub fn offset(&self) -> u64 {
        self.2
    }
    pub fn len(&self) -> u32 {
        self.3
    }
    pub fn is_empty(&self) -> bool {
        self.3 == 0
    }
}

/// A pack being filled. Its id is random, chosen up front, so chunk references are final as
/// soon as a chunk is added; the pack's BLAKE3 is recorded when it is finished.
pub struct PackWriter {
    pub id: String,
    pub buf: Vec<u8>,
    pub refs: Vec<ChunkRef>,
}

impl Default for PackWriter {
    fn default() -> Self {
        PackWriter {
            id: crate::random_id(),
            buf: Vec::new(),
            refs: Vec::new(),
        }
    }
}

impl PackWriter {
    pub fn add(&mut self, chunk_id: &str, sealed: &[u8]) -> ChunkRef {
        let r = ChunkRef(
            chunk_id.to_string(),
            self.id.clone(),
            self.buf.len() as u64,
            sealed.len() as u32,
        );
        self.buf.extend_from_slice(sealed);
        self.refs.push(r.clone());
        r
    }

    pub fn is_full(&self) -> bool {
        self.buf.len() >= PACK_TARGET
    }

    pub fn is_empty(&self) -> bool {
        self.refs.is_empty()
    }

    pub fn hash(&self) -> String {
        blake3::hash(&self.buf).to_hex().to_string()
    }
}
