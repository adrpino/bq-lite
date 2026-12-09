pub const DEFAULT_MAX_UPLOAD_BYTES: usize = 512 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct ResumableUploadSession {
    pub meta: serde_json::Value,
    pub buffer: Vec<u8>,
}

impl ResumableUploadSession {
    #[must_use]
    pub const fn new(meta: serde_json::Value) -> Self {
        Self {
            meta,
            buffer: Vec::new(),
        }
    }
}
