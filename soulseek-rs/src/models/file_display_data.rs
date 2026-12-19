#[derive(Clone, Default)]
pub struct FileDisplayData {
    pub filename: String,
    pub size: u64,
    pub username: String,
    pub speed: u32,
    pub slots: u8,
    pub queue_length: u32,
    pub bitrate: Option<u32>,
    pub length_seconds: Option<u32>,
    /// Lossless audio, by extension or an advertised bit depth; such files
    /// often carry no bitrate.
    pub lossless: bool,
}
