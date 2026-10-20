use crate::{AffinityMask, CpuId, affinity::CPU_SETSIZE};
use std::{
    fs::File,
    io::{self, Read},
    num::NonZeroUsize,
    path::{Path, PathBuf},
};

/// Resource policies for explicitly requested device, IRQ, and counter scans.
#[derive(Debug, Clone, Copy)]
pub struct DiscoveryLimits {
    /// Maximum records in one IRQ discovery or counter table.
    pub irqs: usize,
    /// Maximum queue records and bitmap bits per interface.
    pub queues: usize,
    /// Maximum bytes per metadata file.
    pub metadata_bytes: usize,
    /// Maximum bytes per proc counter file.
    pub counter_bytes: usize,
}

impl Default for DiscoveryLimits {
    fn default() -> Self {
        Self {
            irqs: 4096,
            queues: 4096,
            metadata_bytes: 256 * 1024,
            counter_bytes: 16 * 1024 * 1024,
        }
    }
}

/// Why an explicitly attempted optional observation was unavailable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnavailableReason {
    /// Caller-configured discovery resource bound was exceeded.
    LimitExceeded,
    /// Attribute or device is absent.
    Missing,
    /// Access was denied; this does not identify a managed IRQ.
    PermissionDenied,
    /// Source or feature is unsupported.
    Unsupported,
    /// Text cannot represent the specified value.
    Malformed,
    /// Another I/O error occurred.
    Io,
}

/// A preserved optional-read failure, without formatted per-record messages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Unavailable {
    /// Classification of the failed observation.
    pub reason: UnavailableReason,
    /// Original errno when supplied by Linux.
    pub raw_os_error: Option<i32>,
}

impl From<&io::Error> for Unavailable {
    fn from(error: &io::Error) -> Self {
        let reason = if error
            .get_ref()
            .is_some_and(|inner| inner.is::<ResourceLimit>())
        {
            UnavailableReason::LimitExceeded
        } else {
            match error.kind() {
                io::ErrorKind::NotFound => UnavailableReason::Missing,
                io::ErrorKind::PermissionDenied => UnavailableReason::PermissionDenied,
                io::ErrorKind::Unsupported => UnavailableReason::Unsupported,
                io::ErrorKind::InvalidData | io::ErrorKind::UnexpectedEof => {
                    UnavailableReason::Malformed
                }
                _ => UnavailableReason::Io,
            }
        };
        Self {
            reason,
            raw_os_error: error.raw_os_error(),
        }
    }
}

/// A field is unrequested, observed, or unavailable; numeric zero remains data.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Observation<T> {
    /// No read was requested or needed.
    NotRequested,
    /// Value observed at capture time.
    Value(T),
    /// Attempted read failed with this status.
    Unavailable(Unavailable),
}

impl<T> Observation<T> {
    /// Borrows an observed value without I/O or allocation.
    pub fn value(&self) -> Option<&T> {
        match self {
            Self::Value(value) => Some(value),
            _ => None,
        }
    }
}

pub(crate) fn observe<T>(result: io::Result<T>) -> Observation<T> {
    match result {
        Ok(value) => Observation::Value(value),
        Err(error) => Observation::Unavailable((&error).into()),
    }
}

pub(crate) fn invalid() -> io::Error {
    io::Error::from(io::ErrorKind::InvalidData)
}
pub(crate) fn input() -> io::Error {
    io::Error::from(io::ErrorKind::InvalidInput)
}
#[derive(Debug)]
struct ResourceLimit;
impl std::fmt::Display for ResourceLimit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("discovery resource limit exceeded")
    }
}
impl std::error::Error for ResourceLimit {}
pub(crate) fn limit() -> io::Error {
    io::Error::other(ResourceLimit)
}

pub(crate) struct Reader {
    pub(crate) scratch: String,
    max: usize,
}
#[cfg(test)]
thread_local! { static READS: std::cell::RefCell<Vec<PathBuf>> = const { std::cell::RefCell::new(Vec::new()) }; }
#[cfg(test)]
pub(crate) fn counted_reads<T>(operation: impl FnOnce() -> T) -> (T, Vec<PathBuf>) {
    READS.with(|reads| reads.borrow_mut().clear());
    let result = operation();
    (
        result,
        READS.with(|reads| std::mem::take(&mut *reads.borrow_mut())),
    )
}
impl Reader {
    pub(crate) fn new(max: usize) -> Self {
        Self {
            scratch: String::new(),
            max,
        }
    }
    pub(crate) fn read<T>(
        &mut self,
        path: &Path,
        parse: impl FnOnce(&str) -> io::Result<T>,
    ) -> io::Result<T> {
        #[cfg(test)]
        READS.with(|reads| reads.borrow_mut().push(path.to_owned()));
        self.scratch.clear();
        let max = self.max.checked_add(1).ok_or_else(input)?;
        File::open(path)?
            .take(max as u64)
            .read_to_string(&mut self.scratch)?;
        if self.scratch.len() > self.max {
            return Err(limit());
        }
        parse(self.scratch.trim())
    }
    pub(crate) fn field<T>(
        &mut self,
        path: &mut PathBuf,
        field: &str,
        parse: impl FnOnce(&str) -> io::Result<T>,
    ) -> io::Result<T> {
        path.push(field);
        let result = self.read(path, parse);
        for _ in Path::new(field).components() {
            path.pop();
        }
        result
    }
}

pub(crate) fn number<T: std::str::FromStr>(text: &str) -> io::Result<T> {
    text.parse().map_err(|_| invalid())
}

pub(crate) fn cpu_index(cpus: &[CpuId]) -> io::Result<Vec<Option<NonZeroUsize>>> {
    let mut index = vec![None; cpus.iter().map(|cpu| cpu.get() + 1).max().unwrap_or(0)];
    for (row, cpu) in cpus.iter().enumerate() {
        let slot = &mut index[cpu.get()];
        if slot.is_some() {
            return Err(input());
        }
        *slot = NonZeroUsize::new(row + 1);
    }
    Ok(index)
}

pub(crate) fn validate_cpus(cpus: &[CpuId]) -> io::Result<()> {
    let mut seen = [false; CPU_SETSIZE];
    for cpu in cpus {
        if std::mem::replace(&mut seen[cpu.get()], true) {
            return Err(input());
        }
    }
    Ok(())
}

pub(crate) fn numbered_path(root: &Path, prefix: &str, mut id: usize, path: &mut PathBuf) {
    let mut bytes = [0_u8; 32];
    let mut start = bytes.len();
    loop {
        start -= 1;
        bytes[start] = b'0' + (id % 10) as u8;
        id /= 10;
        if id == 0 {
            break;
        }
    }
    start -= prefix.len();
    bytes[start..start + prefix.len()].copy_from_slice(prefix.as_bytes());
    path.clear();
    path.push(root);
    // Only ASCII prefixes and decimal digits are supplied internally.
    path.push(std::str::from_utf8(&bytes[start..]).unwrap());
}

pub(crate) fn cpu_list(text: &str) -> io::Result<AffinityMask> {
    let mut mask = AffinityMask::new();
    if text.is_empty() {
        return Ok(mask);
    }
    for field in text.split(',') {
        let (first, last) = match field.split_once('-') {
            Some((first, last)) => (number::<usize>(first)?, number::<usize>(last)?),
            None => {
                let value = number(field)?;
                (value, value)
            }
        };
        if first > last || last >= CPU_SETSIZE {
            return Err(invalid());
        }
        for id in first..=last {
            mask.insert(CpuId(id));
        }
    }
    Ok(mask)
}

pub(crate) fn hex_words(text: &str, bits: usize) -> io::Result<Vec<u32>> {
    let mut words = Vec::new();
    for field in text.rsplit(',') {
        if field.is_empty() || field.len() > 8 {
            return Err(invalid());
        }
        let word = u32::from_str_radix(field, 16).map_err(|_| invalid())?;
        let start = words.len().checked_mul(32).ok_or_else(invalid)?;
        if word != 0 && (start >= bits || 32 - word.leading_zeros() as usize > bits - start) {
            return Err(invalid());
        }
        words.push(word);
    }
    while words.last() == Some(&0) {
        words.pop();
    }
    Ok(words)
}

pub(crate) fn hex_cpu_mask(text: &str) -> io::Result<AffinityMask> {
    let mut mask = AffinityMask::new();
    for (index, mut word) in hex_words(text, CPU_SETSIZE)?.into_iter().enumerate() {
        while word != 0 {
            let bit = word.trailing_zeros() as usize;
            mask.insert(CpuId(index * 32 + bit));
            word &= word - 1;
        }
    }
    Ok(mask)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parsers_keep_cpu_domains_and_reject_unbounded_expansion() {
        assert!(cpu_list("9-2").is_err());
        assert!(cpu_list("0-18446744073709551615").is_err());
        assert!(cpu_list(&CPU_SETSIZE.to_string()).is_err());
        let mask = hex_cpu_mask("1,00000000,00000001").unwrap();
        assert_eq!(mask.iter().map(CpuId::get).collect::<Vec<_>>(), [0, 64]);
        let beyond = format!("1{}", ",00000000".repeat(CPU_SETSIZE / 32));
        assert!(hex_cpu_mask(&beyond).is_err());
        assert!(hex_words("100000000", 64).is_err());
    }
    #[test]
    fn oversized_field_is_typed_unavailable_not_truncated_success() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("field");
        std::fs::write(&path, "12345").unwrap();
        let result = observe(Reader::new(4).read(&path, number::<u32>));
        assert!(matches!(
            result,
            Observation::Unavailable(Unavailable {
                reason: UnavailableReason::LimitExceeded,
                ..
            })
        ));
        assert_eq!(Reader::new(5).read(&path, number::<u32>).unwrap(), 12345);
    }
}
