/// Configuration for the [`StorageService`](crate::StorageService).
#[derive(Debug, Clone)]
pub struct StorageConfig {
    /// Maximum upload file size in bytes (default: 5 MB).
    pub max_file_size: usize,
    /// Maximum download size in bytes (default: 100 MB).
    pub max_download_size: u64,
    /// Maximum decoded image allocation in bytes (default: 50 MB).
    pub max_image_alloc: u64,
    /// Maximum decoded image dimension per side in pixels (default: 10 000).
    pub max_image_dimension: u32,
    /// `Cache-Control` for uploads under newly generated, never reused keys (default: 1 year).
    pub default_cache_control: String,
    /// `Cache-Control` for [`upload_image_with_key`](crate::StorageService::upload_image_with_key),
    /// whose caller-supplied keys may be overwritten later (default: `no-cache`). A long max-age
    /// there would let browsers and CDNs keep serving the replaced image.
    pub overwrite_cache_control: String,
    /// Reject images whose real format differs from the declared content type
    /// (default: true). Blocks polyglot files that claim to be one type and are another.
    pub strict_content_type: bool,
    /// Images decoded and resized at the same time (default: available CPU parallelism, at
    /// least 1). Further uploads wait asynchronously instead of piling decoded images into
    /// memory on Tokio's blocking pool.
    pub max_concurrent_image_jobs: usize,
}

impl Default for StorageConfig {
    fn default() -> Self {
        Self {
            max_file_size: 5 * 1024 * 1024,
            max_download_size: 100 * 1024 * 1024,
            max_image_alloc: 50 * 1024 * 1024,
            max_image_dimension: 10_000,
            default_cache_control: "max-age=31536000".to_string(),
            overwrite_cache_control: "no-cache".to_string(),
            strict_content_type: true,
            max_concurrent_image_jobs: std::thread::available_parallelism()
                .map_or(1, std::num::NonZeroUsize::get),
        }
    }
}
