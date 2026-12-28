//! The log bundle of Plex: one ZIP with every log file of the server. The files are inflated here and never written to
//! a disk, and their names are only compared.

use std::io::{Cursor, Read as _};
use std::time::Duration;

use jiff::Timestamp;
use zip::ZipArchive;

use super::PlexClient;
use crate::core::error::{Error, ErrorKind, Result};
use crate::core::files::random_u64;
use crate::core::http::{Request, Response};

const MAX_BUNDLE_BYTES: u64 = 256 << 20;
const MAX_ENTRIES: usize = 64;
/// How a Plex would answer that does not take a parameter it does not know.
const REFUSED: [u16; 2] = [400, 404];
const MAX_INFLATED_BYTES: u64 = 512 << 20;
/// Enough for the lines that Plex writes while it makes the bundle.
const TAIL_BYTES: usize = 256 << 10;

pub struct LogBundle {
    name: String,
    archive: ZipArchive<Cursor<Vec<u8>>>,
    /// The places of the server log files, the oldest first.
    files: Vec<usize>,
    /// How much may still be inflated.
    left: u64,
    /// The requests of this run that can be in the log, the oldest first.
    pub own_requests: Vec<OwnRequest>,
}

/// A request for the logs. Plex logs it too.
#[derive(Clone)]
pub struct OwnRequest {
    /// In the request, and so in the line that Plex logs about it. No other request has it.
    pub mark: String,
    /// When Plex answered it with a bundle, by its own clock. `None` when it refused the mark.
    pub answered_at: Option<Timestamp>,
}

impl PlexClient {
    pub fn log_bundle(&self) -> Result<LogBundle> {
        let mark = random_mark();
        let marked = self.marked_logs(&mark).accept_status(&REFUSED).send()?;
        if REFUSED.contains(&marked.status) {
            return self.open_logs(self.logs().send()?, mark, None);
        }
        let answered_at = marked.date();
        self.open_logs(marked, mark, answered_at)
    }

    /// Asks once more, with a new mark and for no longer than `timeout`. This log can have the line about the
    /// `earlier` request too.
    pub fn newer_log_bundle(&self, earlier: &LogBundle, timeout: Duration) -> Result<LogBundle> {
        let mark = random_mark();
        let request = self.marked_logs(&mark).timeout(timeout).without_retries();
        let answer = request.send()?;
        let answered_at = answer.date();
        let mut newer = self.open_logs(answer, mark, answered_at)?;
        let earlier = earlier.own_requests.iter().cloned();
        newer.own_requests.splice(..0, earlier);
        Ok(newer)
    }

    fn logs(&self) -> Request<'_> {
        self.read("/diagnostics/logs").body_limit(MAX_BUNDLE_BYTES)
    }

    fn marked_logs(&self, mark: &str) -> Request<'_> {
        self.logs().query("mediactl", mark)
    }

    fn open_logs(
        &self,
        answer: Response,
        mark: String,
        answered_at: Option<Timestamp>,
    ) -> Result<LogBundle> {
        answer.reject_web_page("its logs")?;
        let mut bundle = LogBundle::open(self.http.name(), answer.body, MAX_INFLATED_BYTES)?;
        bundle.own_requests.push(OwnRequest { mark, answered_at });
        Ok(bundle)
    }
}

/// It is no secret. It only has to differ from the marks of other runs.
fn random_mark() -> String {
    format!("{:016x}", random_u64())
}

impl LogBundle {
    fn open(name: &str, zip: Vec<u8>, max_inflated: u64) -> Result<Self> {
        let archive = ZipArchive::new(Cursor::new(zip)).map_err(|_| broken(name))?;
        let mut files: Vec<(u32, usize)> = (0..archive.len())
            .filter_map(|index| {
                let entry = archive.name_for_index(index)?.ok()?;
                Some((rotation(&entry)?, index))
            })
            .collect();
        if files.is_empty() {
            return Err(bad(name, "gave a log bundle without the log of the server"));
        }
        if files.len() > MAX_ENTRIES {
            return Err(bad(name, "gave a log bundle with too many files"));
        }
        files.sort_unstable_by(|a, b| b.cmp(a));
        Ok(Self {
            name: name.to_owned(),
            archive,
            files: files.into_iter().map(|(_, index)| index).collect(),
            left: max_inflated,
            own_requests: Vec::new(),
        })
    }

    /// The end of the newest file.
    pub fn tail(&mut self) -> Result<Vec<u8>> {
        let mut tail = Vec::new();
        if let Some(newest) = self.files.last().copied() {
            self.inflate(newest, &mut |bytes| {
                tail.extend_from_slice(bytes);
                if tail.len() > 2 * TAIL_BYTES {
                    tail.drain(..tail.len() - TAIL_BYTES);
                }
            })?;
        }
        Ok(tail)
    }

    /// Gives every file, the oldest first, in pieces.
    pub fn read(&mut self, on_bytes: &mut dyn FnMut(&[u8])) -> Result<()> {
        for index in self.files.clone() {
            self.inflate(index, on_bytes)?;
            // The last line of a file must not run into the next file.
            on_bytes(b"\n");
        }
        Ok(())
    }

    /// Counts what really comes out. The size in the ZIP is only a claim.
    fn inflate(&mut self, index: usize, on_bytes: &mut dyn FnMut(&[u8])) -> Result<()> {
        let mut file = self
            .archive
            .by_index(index)
            .map_err(|_| broken(&self.name))?;
        let mut buffer = vec![0; 64 << 10];
        loop {
            let count = file.read(&mut buffer).map_err(|_| broken(&self.name))?;
            if count == 0 {
                return Ok(());
            }
            self.left = self
                .left
                .checked_sub(count as u64)
                .ok_or_else(|| bad(&self.name, "gave a log bundle that is too large to read"))?;
            on_bytes(&buffer[..count]);
        }
    }
}

/// 0 for `Plex Media Server.log`, 3 for `Plex Media Server.3.log`. `None` for the log of anything else.
fn rotation(entry: &str) -> Option<u32> {
    let name = entry.rsplit(['/', '\\']).next()?;
    let middle = name
        .strip_prefix("Plex Media Server")?
        .strip_suffix("log")?
        .strip_prefix('.')?;
    if middle.is_empty() {
        return Some(0);
    }
    let digits = middle.strip_suffix('.')?;
    let is_number = !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit());
    is_number.then(|| digits.parse().ok()).flatten()
}

fn broken(name: &str) -> Error {
    bad(name, "gave a log bundle that can't be read")
}

fn bad(name: &str, what: &str) -> Error {
    Error::new(ErrorKind::BadResponse, format!("{name} {what}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;
    use zip::ZipWriter;
    use zip::write::SimpleFileOptions;

    fn zip_of(files: &[(&str, &[u8])]) -> Vec<u8> {
        let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
        for (name, content) in files {
            writer
                .start_file(*name, SimpleFileOptions::default())
                .unwrap();
            writer.write_all(content).unwrap();
        }
        writer.finish().unwrap().into_inner()
    }

    fn read_with(zip: Vec<u8>, max: u64) -> Result<String> {
        let mut bundle = LogBundle::open("plex", zip, max)?;
        let mut all = Vec::new();
        bundle.read(&mut |bytes| all.extend_from_slice(bytes))?;
        Ok(String::from_utf8_lossy(&all).into_owned())
    }

    #[test]
    fn only_the_server_log_is_read_and_the_oldest_comes_first() {
        let zip = zip_of(&[
            ("Plex Media Server.log", b"newest"),
            ("Plex Media Server.10.log", b"oldest"),
            ("logs/Plex Media Server.2.log", b"older"),
            ("../../Plex Media Server.1.log", b"new\n"),
            ("Plex Media Scanner.log", b"no"),
            ("Plex Media Server.log.exe", b"no"),
            ("Plex Media Server.x.log", b"no"),
            ("Plex Media Server.log/other.log", b"no"),
            ("com.plexapp.system.log", b"no"),
        ]);
        assert_eq!(
            read_with(zip, 1000).unwrap(),
            "oldest\nolder\nnew\n\nnewest\n"
        );
    }

    #[test]
    fn a_bomb_is_stopped_by_what_comes_out() {
        let zeros = vec![b'0'; 3 << 20];
        let mut zip = zip_of(&[("Plex Media Server.log", &zeros)]);
        assert!(zip.len() < 10_000);
        assert_eq!(
            read_with(zip.clone(), 3 << 20).unwrap().len(),
            (3 << 20) + 1
        );
        let error = read_with(zip.clone(), (3 << 20) - 1).unwrap_err();
        assert_eq!(error.kind, ErrorKind::BadResponse);
        assert!(error.message.contains("too large"), "{error}");
        // The header claims that the file is tiny.
        let size = u32::try_from(zeros.len()).unwrap().to_le_bytes();
        let places: Vec<usize> = (0..zip.len() - 4)
            .filter(|at| zip[*at..*at + 4] == size)
            .collect();
        assert_ne!(places.len(), 0);
        for at in places {
            zip[at..at + 4].copy_from_slice(&1_u32.to_le_bytes());
        }
        assert!(read_with(zip, 1 << 20).is_err());
    }

    #[test]
    fn two_files_share_one_limit() {
        let half = vec![b'0'; 600];
        let zip = zip_of(&[
            ("Plex Media Server.log", &half),
            ("Plex Media Server.1.log", &half),
        ]);
        assert!(read_with(zip.clone(), 1200).is_ok());
        assert!(read_with(zip, 1199).is_err());
    }

    #[test]
    fn a_bundle_that_is_broken_or_strange_is_a_bad_response() {
        let good = zip_of(&[("Plex Media Server.log", b"some text that is stored here")]);
        let cut = good[..good.len() - 30].to_vec();
        let mut damaged = good.clone();
        damaged[60] ^= 0xff;
        let names: Vec<String> = (0..65)
            .map(|number| format!("Plex Media Server.{number}.log"))
            .collect();
        let many: Vec<(&str, &[u8])> = names
            .iter()
            .map(|name| (name.as_str(), &b"x"[..]))
            .collect();
        for zip in [
            Vec::new(),
            b"not a zip".to_vec(),
            cut,
            damaged,
            zip_of(&[("Other.log", b"x")]),
            zip_of(&many),
        ] {
            assert_eq!(
                read_with(zip, 1000).unwrap_err().kind,
                ErrorKind::BadResponse
            );
        }
        assert!(read_with(zip_of(&many[..64]), 1000).is_ok());
    }

    #[test]
    fn the_tail_is_the_end_of_the_newest_file() {
        let mut long = vec![b'x'; 3 * TAIL_BYTES];
        long.extend_from_slice(b"end");
        let zip = zip_of(&[
            ("Plex Media Server.log", &long),
            ("Plex Media Server.1.log", b"old"),
        ]);
        let mut bundle = LogBundle::open("plex", zip, 10 << 20).unwrap();
        let tail = bundle.tail().unwrap();
        assert!(tail.ends_with(b"xend") && tail.len() <= 2 * TAIL_BYTES);
    }
}
