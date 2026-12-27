//! Portable source checks inspect regular entries without extracting or running them.
use crate::{err, Result};
use flate2::read::GzDecoder;
use std::io::Read;

pub fn check(input: impl Read) -> Result<String> {
    const MAX_EXPANDED: u64 = 512 << 20;
    const MAX_JSON: u64 = 8 << 20;
    let mut archive = tar::Archive::new(GzDecoder::new(input).take(MAX_EXPANDED));
    let mut files = 0;
    let mut json = 0;
    for entry in archive.entries().map_err(err)? {
        let mut entry = entry.map_err(err)?;
        if !entry.header().entry_type().is_file() {
            continue;
        }
        files += 1;
        if entry
            .path()
            .map_err(err)?
            .extension()
            .is_some_and(|ext| ext == "json")
        {
            if entry.size() > MAX_JSON {
                return Err("JSON file exceeds the 8 MiB inspection limit.".into());
            }
            let mut data = Vec::new();
            entry.read_to_end(&mut data).map_err(err)?;
            serde_json::from_slice::<serde_json::Value>(&data).map_err(|e| {
                format!(
                    "Invalid JSON in {}: {e}",
                    entry.path().unwrap_or_default().display()
                )
            })?;
            json += 1;
        }
    }
    let mut stream = archive.into_inner();
    std::io::copy(&mut stream, &mut std::io::sink()).map_err(err)?;
    if stream.limit() == 0 {
        return Err("Archive reaches the 512 MiB expanded size limit.".into());
    }
    if files == 0 {
        return Err("No regular files in the source archive.".into());
    }
    Ok(format!("Found {files} files. Parsed {json} JSON files. Shell syntax and project scripts were not run."))
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::{write::GzEncoder, Compression};

    fn fixture(files: &[(&str, &[u8])]) -> Vec<u8> {
        let mut builder = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::fast()));
        for (path, data) in files {
            let mut header = tar::Header::new_gnu();
            header.set_size(data.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            builder.append_data(&mut header, path, *data).unwrap();
        }
        builder.into_inner().unwrap().finish().unwrap()
    }

    #[test]
    fn portable_checks_only_read_archive_entries() {
        let valid = fixture(&[
            ("demo/priism-actions.sh", b"exit 1"),
            ("demo/data.json", b"{}"),
        ]);
        assert!(check(valid.as_slice()).unwrap().contains("Parsed 1 JSON"));
        assert!(check(&valid[..valid.len() - 5]).is_err());
        assert!(check(fixture(&[]).as_slice()).is_err());
        assert!(check(fixture(&[("demo/data.json", b"{")]).as_slice()).is_err());
    }
}
