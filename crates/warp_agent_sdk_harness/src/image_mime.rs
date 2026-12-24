use std::path::Path;

use mime_guess::from_path;

/// Max image size is 3.75 MB (accounting for ~33% Base64 inflation on a 5 MB wire cap).
pub const MAX_IMAGE_SIZE_BYTES: usize = 3750 * 1000;

/// How many leading bytes of a file are enough for `infer_mime_type` to match a magic-number
/// signature.
pub const MIME_SNIFF_BYTES: usize = 8 * 1024;

/// Supported image MIME types for agent mode.
pub const SUPPORTED_IMAGE_MIME_TYPES: &[&str] = &[
    "image/png",
    "image/jpeg",
    "image/jpg",
    "image/gif",
    "image/webp",
];

/// Returns the MIME type for `path`, preferring magic-byte detection from `file_bytes` and falling
/// back to the path's extension when the magic bytes don't yield a confident match.
pub fn infer_mime_type(path: &Path, file_bytes: &[u8]) -> String {
    infer::get(file_bytes)
        .map(|kind| kind.mime_type().to_string())
        .unwrap_or_else(|| from_path(path).first_or_octet_stream().to_string())
}

/// Checks if the given MIME type is a supported image type.
pub fn is_supported_image_mime_type(mime_type: &str) -> bool {
    SUPPORTED_IMAGE_MIME_TYPES.contains(&mime_type)
}
