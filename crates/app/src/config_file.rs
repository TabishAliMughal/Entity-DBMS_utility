//! Reading and writing a server's settings file (`my.ini`, `postgresql.conf`). Every save keeps
//! the file it replaces next to it, so a change can be taken back.

use std::io::{Error, ErrorKind, Result};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// The text with `\n` line ends, and whether the file used `\r\n`.
pub fn load(path: &Path) -> Result<(String, bool)> {
    // Rewriting another encoding as UTF-8 would damage it.
    let text = String::from_utf8(std::fs::read(path)?)
        .map_err(|_| Error::new(ErrorKind::InvalidData, "the file is not UTF-8 text; edit it in another editor"))?;
    let windows = text.contains("\r\n");
    Ok((text.replace("\r\n", "\n"), windows))
}

/// Copies the file to a new `.bak` next to it, then writes `text`. Returns the copy's path.
pub fn save(path: &Path, text: &str, windows: bool) -> Result<PathBuf> {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis());
    let mut name = path.file_name().unwrap_or_default().to_owned();
    name.push(format!(".{now}.bak"));
    let backup = path.with_file_name(name);
    std::fs::copy(path, &backup)?;
    let text = text.replace("\r\n", "\n");
    let text = if windows { text.replace('\n', "\r\n") } else { text };
    // Written in place, so that the file keeps its owner and permissions.
    std::fs::write(path, text)?;
    Ok(backup)
}

#[cfg(test)]
mod tests {
    #[test]
    fn saving_keeps_line_ends_and_the_old_file() {
        let dir = std::env::temp_dir().join(format!("sqv-config-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("my.ini");
        std::fs::write(&file, "[mysqld]\r\nport=3306\r\n").unwrap();
        let (text, windows) = super::load(&file).unwrap();
        assert_eq!((text.as_str(), windows), ("[mysqld]\nport=3306\n", true));
        let backup = super::save(&file, &text.replace("3306", "3307"), windows).unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "[mysqld]\r\nport=3307\r\n");
        assert_eq!(std::fs::read_to_string(backup).unwrap(), "[mysqld]\r\nport=3306\r\n");
        std::fs::write(&file, [0xff, 0xfe, 0]).unwrap();
        assert!(super::load(&file).is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
