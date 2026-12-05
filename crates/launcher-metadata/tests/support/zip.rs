//! Zip fixture builder shared by the installer tests.
//!
//! Everything is written into a `Cursor<Vec<u8>>`; nothing touches the filesystem. The symlink
//! helper sets the raw external attributes because `unix_permissions` masks the file-type bits.

use std::io::{Cursor, Write};

use zip::write::SimpleFileOptions;

/// Build a zip with plain file entries.
pub fn zip_bytes(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
    for (name, bytes) in entries {
        writer
            .start_file(*name, SimpleFileOptions::default())
            .expect("test entry starts");
        writer.write_all(bytes).expect("test entry writes");
    }
    writer.finish().expect("test zip finishes").into_inner()
}

/// Build a zip with one symlink entry at a Unix mode that `is_symlink` recognises.
pub fn zip_with_symlink(name: &str, target: &str) -> Vec<u8> {
    let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
    let options = SimpleFileOptions::default().system(zip::System::Unix);
    // 0o120777 is S_IFLNK | 0777; the writer's unix_permissions masks the type bits
    let options = options.external_attributes(0o120777u32 << 16);
    writer
        .start_file(name, options)
        .expect("symlink entry starts");
    writer.write_all(target.as_bytes()).expect("symlink writes");
    writer.finish().expect("test zip finishes").into_inner()
}
