//! Explicit cold CPU capability discovery.
//! Advertised inputs are not measurements or history-aware scheduler priorities.

use crate::linux_io::{Reader, cpu_index, invalid, number, numbered_path, observe, validate_cpus};
use crate::{AffinityMask, CpuId, DiscoveryLimits, Observation, Unavailable, UnavailableReason};
use std::{
    io,
    path::{Path, PathBuf},
};

/// Decodes AMD CPPC CAP1 highest performance (bits 31:24).
/// AMD_CPPC_HIGHEST_PERF_MASK.
#[inline]
pub const fn amd_highest_performance(cap1: u64) -> u8 {
    ((cap1 >> 24) & 0xff) as u8
}

/// Decodes Intel HWP highest performance (bits 7:0, excluding bit 8).
/// HWP_HIGHEST_PERF.
#[inline]
pub const fn intel_highest_performance(capabilities: u64) -> u8 {
    (capabilities & 0xff) as u8
}

/// One explicitly selected raw sysfs source, with no automatic fallback.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CpuPerformanceSource {
    /// Cached AMD preferred-core rank, not normalized highest performance.
    AmdPreferredCore,
    /// Scheduler capacity scale, not current load or spare runqueue capacity.
    CpuCapacity,
    /// Raw unsigned ACPI CPPC highest performance.
    AcpiCppcHighestPerf,
}

/// Owned raw observations in input order. Cloning allocates; queries borrow.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CpuPerformanceSnapshot {
    source: CpuPerformanceSource,
    values: Box<[(CpuId, Option<u64>)]>,
}
impl CpuPerformanceSnapshot {
    /// Source and scale of every row.
    pub fn source(&self) -> CpuPerformanceSource {
        self.source
    }
    /// Input-ordered observations; missing attributes retain `None`.
    pub fn values(&self) -> &[(CpuId, Option<u64>)] {
        &self.values
    }
}

/// Reads only the requested source during setup. Missing attributes are unknown;
/// other errors propagate. No affinity, online, vendor or driver probes occur.
pub fn discover_cpu_performance(
    cpus: &[CpuId],
    source: CpuPerformanceSource,
) -> io::Result<CpuPerformanceSnapshot> {
    raw_at(Path::new("/sys/devices/system/cpu"), cpus, source)
}

fn raw_at(
    root: &Path,
    cpus: &[CpuId],
    source: CpuPerformanceSource,
) -> io::Result<CpuPerformanceSnapshot> {
    validate_cpus(cpus)?;
    let field = match source {
        CpuPerformanceSource::AmdPreferredCore => "cpufreq/amd_pstate_prefcore_ranking",
        CpuPerformanceSource::CpuCapacity => "cpu_capacity",
        CpuPerformanceSource::AcpiCppcHighestPerf => "acpi_cppc/highest_perf",
    };
    let mut reader = Reader::new(DiscoveryLimits::default().metadata_bytes);
    let mut path = PathBuf::new();
    let mut values = Vec::with_capacity(cpus.len());
    for &cpu in cpus {
        numbered_path(root, "cpu", cpu.get(), &mut path);
        let value = match reader.field(&mut path, field, number) {
            Ok(value) => Some(value),
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(error),
        };
        values.push((cpu, value));
    }
    Ok(CpuPerformanceSnapshot {
        source,
        values: values.into_boxed_slice(),
    })
}

/// Reads the optional x86 debugfs priority table once. Values are the stored
/// signed scheduler priorities, not ITMT enablement or a complete HFI model.
/// Missing table/rows remain unknown; no mounting, MSR fallback or refresh occurs.
#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
pub fn discover_x86_core_priorities(
    debugfs_x86: &Path,
    cpus: &[CpuId],
) -> io::Result<Vec<(CpuId, Option<i32>)>> {
    let index = cpu_index(cpus)?;
    let mut rows: Vec<_> = cpus.iter().map(|&cpu| (cpu, None)).collect();
    if cpus.is_empty() {
        return Ok(rows);
    }
    let result = Reader::new(DiscoveryLimits::default().counter_bytes).read(
        &debugfs_x86.join("sched_core_priority"),
        |text| {
            let mut lines = text.lines();
            if lines.next() != Some("CPU #\tPriority") {
                return Err(invalid());
            }
            for line in lines {
                let mut fields = line.split_ascii_whitespace();
                let cpu = number::<usize>(fields.next().ok_or_else(invalid)?)?;
                let priority = number::<i32>(fields.next().ok_or_else(invalid)?)?;
                if fields.next().is_some() {
                    return Err(invalid());
                }
                if let Some(Some(row)) = index.get(cpu) {
                    rows[row.get() - 1].1 = Some(priority);
                }
            }
            Ok(())
        },
    );
    match result {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        other => other?,
    }
    Ok(rows)
}

/// Requested preferred-core source-selection policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PriorityPolicy {
    /// Read only AMD's cached rank. No source probes or fallback.
    AmdCachedOnly,
    /// Use cached AMD rank, then fresh CPPC only for missing/unsupported cache.
    AmdCachedThenCppc,
    /// Reconstruct Intel's advertised CPPC/non-255 or HWP input rule.
    IntelCppcThenHwp,
}

/// Optional setup work. MSR and comparison reads are disabled by default.
#[derive(Debug, Clone, Copy)]
pub struct PreferredCoreOptions {
    /// Caller-selected platform/input policy; not autodetected.
    pub policy: PriorityPolicy,
    /// Permit read-only MSR fallback/diagnosis after checking CPU feature context.
    pub read_msr: bool,
    /// Read comparison sources including AMD normalized highest performance.
    pub diagnostics: bool,
}
impl PreferredCoreOptions {
    /// Selects a policy with MSR access and comparison reads disabled.
    pub const fn new(policy: PriorityPolicy) -> Self {
        Self {
            policy,
            read_msr: false,
            diagnostics: false,
        }
    }
}

/// Compatible ordinal hint scales. Neither encodes time or a speedup ratio.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PriorityScale {
    /// AMD preferred-core/CPPC byte interpretation.
    AmdPreferred,
    /// Intel advertised ITMT input reconstruction.
    IntelItmtInput,
}

/// Provenance of a selected hint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrioritySource {
    /// Directly read AMD driver cache.
    AmdCached,
    /// Fresh CPPC after explicitly applying AMD's u8 assignment conversion.
    AmdCppc,
    /// AMD CAP1 bits 31:24.
    AmdMsr,
    /// Intel successful non-255 CPPC highest performance.
    IntelCppc,
    /// Intel HWP capability bits 7:0.
    IntelHwp,
}

/// An advertised hint, never a timed workload result or stored scheduler query.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PreferredCoreHint {
    /// Ordinal value; equal numbers remain ties.
    pub value: u32,
    /// Scale used to reject incompatible placement comparisons.
    pub scale: PriorityScale,
    /// Exact selected source; fresh inputs do not prove scheduler state.
    pub source: PrioritySource,
}

/// Source observations for one CPU. Unneeded reads stay `NotRequested`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PriorityObservation {
    /// Selected logical CPU.
    pub cpu: CpuId,
    /// Selected advertised hint, if available.
    pub selected: Option<PreferredCoreHint>,
    /// AMD cache observation.
    pub amd_cached: Observation<u32>,
    /// Original CPPC value, preserved before any AMD narrowing.
    pub cppc: Observation<u32>,
    /// Complete register when access was requested and supported.
    pub msr: Observation<u64>,
    /// AMD frequency-scaling numerator; never a preference fallback.
    pub amd_normalized: Observation<u32>,
}

/// Immutable preferred-core capture with O(1) borrowed CPU lookup.
/// Cloning allocates; no watcher, clock, lock or syscall runs in accessors.
#[derive(Debug, Clone)]
pub struct PreferredCoreSnapshot {
    policy: PriorityPolicy,
    rows: Box<[PriorityObservation]>,
    index: Box<[Option<std::num::NonZeroUsize>]>,
}
impl PreferredCoreSnapshot {
    /// Input policy, including which fallback was explicitly permitted.
    pub fn policy(&self) -> PriorityPolicy {
        self.policy
    }
    /// Observations in input order.
    pub fn cpus(&self) -> &[PriorityObservation] {
        &self.rows
    }
    /// Borrows a selected CPU's observations in constant time.
    pub fn priority(&self, cpu: CpuId) -> Option<&PriorityObservation> {
        self.rows
            .get(self.index.get(cpu.get()).copied().flatten()?.get() - 1)
    }
}

/// Captures only needed sources, plus explicitly requested comparisons.
///
/// Userspace CPPC permission/missing errors do not prove the kernel used HWP. This reconstructs
/// available advertised inputs and preserves those errors, not scheduler history.
pub fn discover_preferred_cores(
    cpus: &[CpuId],
    options: &PreferredCoreOptions,
) -> io::Result<PreferredCoreSnapshot> {
    preferred_at(
        Path::new("/sys/devices/system/cpu"),
        Path::new("/dev/cpu"),
        Path::new("/proc/cpuinfo"),
        cpus,
        options,
    )
}

fn hint(value: u32, source: PrioritySource) -> PreferredCoreHint {
    let scale = match source {
        PrioritySource::IntelCppc | PrioritySource::IntelHwp => PriorityScale::IntelItmtInput,
        _ => PriorityScale::AmdPreferred,
    };
    PreferredCoreHint {
        value,
        scale,
        source,
    }
}

fn optional_number(
    reader: &mut Reader,
    path: &mut PathBuf,
    field: &str,
) -> io::Result<Observation<u32>> {
    match reader.field(path, field, number) {
        Err(error) if error.kind() == io::ErrorKind::InvalidData => Err(error),
        result => Ok(observe(result)),
    }
}

fn missing_cache(value: &Observation<u32>) -> bool {
    matches!(
        value,
        Observation::Unavailable(Unavailable {
            reason: UnavailableReason::Missing | UnavailableReason::Unsupported,
            ..
        })
    )
}

pub(crate) fn preferred_at(
    root: &Path,
    msr_root: &Path,
    cpuinfo: &Path,
    cpus: &[CpuId],
    options: &PreferredCoreOptions,
) -> io::Result<PreferredCoreSnapshot> {
    let index = cpu_index(cpus)?;
    let mut rows = Vec::with_capacity(cpus.len());
    let mut reader = Reader::new(DiscoveryLimits::default().metadata_bytes);
    let mut path = PathBuf::new();
    let mut features = None;
    let amd = options.policy != PriorityPolicy::IntelCppcThenHwp;
    for &cpu in cpus {
        numbered_path(root, "cpu", cpu.get(), &mut path);
        let mut row = PriorityObservation {
            cpu,
            selected: None,
            amd_cached: Observation::NotRequested,
            cppc: Observation::NotRequested,
            msr: Observation::NotRequested,
            amd_normalized: Observation::NotRequested,
        };
        if amd {
            row.amd_cached = optional_number(
                &mut reader,
                &mut path,
                "cpufreq/amd_pstate_prefcore_ranking",
            )?;
        }
        let fallback = amd
            && options.policy == PriorityPolicy::AmdCachedThenCppc
            && missing_cache(&row.amd_cached);
        if !amd || fallback {
            row.cppc = optional_number(&mut reader, &mut path, "acpi_cppc/highest_perf")?;
        } else if options.diagnostics {
            row.cppc = observe(reader.field(&mut path, "acpi_cppc/highest_perf", number));
        }
        if amd && options.diagnostics {
            row.amd_normalized =
                observe(reader.field(&mut path, "cpufreq/amd_pstate_highest_perf", number));
        }
        row.selected = if amd {
            row.amd_cached
                .value()
                .map(|&value| hint(value, PrioritySource::AmdCached))
                .or_else(|| {
                    if fallback {
                        row.cppc
                            .value()
                            .map(|&value| hint(u32::from(value as u8), PrioritySource::AmdCppc))
                    } else {
                        None
                    }
                })
        } else {
            row.cppc
                .value()
                .filter(|&&value| value != 255)
                .map(|&value| hint(value, PrioritySource::IntelCppc))
        };
        let need_msr = options.read_msr
            && (options.diagnostics
                || (!amd && row.selected.is_none())
                || (fallback && row.selected.is_none()));
        if need_msr {
            if features.is_none() {
                features = Some(msr_features(cpuinfo, amd));
            }
            row.msr = match features.as_ref().unwrap() {
                Ok(supported) if supported.contains(cpu) => observe(read_msr(msr_root, cpu, amd)),
                Ok(_) => Observation::Unavailable(Unavailable {
                    reason: UnavailableReason::Unsupported,
                    raw_os_error: None,
                }),
                Err(error) => Observation::Unavailable(*error),
            };
            if row.selected.is_none() && (!amd || fallback) {
                row.selected = row.msr.value().map(|&raw| {
                    if amd {
                        hint(
                            u32::from(amd_highest_performance(raw)),
                            PrioritySource::AmdMsr,
                        )
                    } else {
                        hint(
                            u32::from(intel_highest_performance(raw)),
                            PrioritySource::IntelHwp,
                        )
                    }
                });
            }
        }
        rows.push(row);
    }
    Ok(PreferredCoreSnapshot {
        policy: options.policy,
        rows: rows.into_boxed_slice(),
        index: index.into_boxed_slice(),
    })
}

fn msr_features(path: &Path, amd: bool) -> Result<AffinityMask, Unavailable> {
    #[cfg(not(any(target_arch = "x86", target_arch = "x86_64")))]
    {
        let _ = (path, amd);
        return Err(Unavailable {
            reason: UnavailableReason::Unsupported,
            raw_os_error: None,
        });
    }
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    Reader::new(DiscoveryLimits::default().counter_bytes)
        .read(path, |text| {
            let mut result = AffinityMask::new();
            for block in text.split("\n\n") {
                let field = |name| {
                    block
                        .lines()
                        .filter_map(|line| line.split_once(':'))
                        .find(|(key, _)| key.trim() == name)
                        .map(|(_, value)| value.trim())
                };
                let Some(id) = field("processor").and_then(|value| value.parse::<usize>().ok())
                else {
                    continue;
                };
                if id < crate::affinity::CPU_SETSIZE
                    && field("vendor_id") == Some(if amd { "AuthenticAMD" } else { "GenuineIntel" })
                    && field("flags").is_some_and(|flags| {
                        flags
                            .split_ascii_whitespace()
                            .any(|flag| flag == if amd { "cppc" } else { "hwp" })
                    })
                {
                    result.insert(CpuId(id));
                }
            }
            Ok(result)
        })
        .map_err(|error| (&error).into())
}

fn read_msr(root: &Path, cpu: CpuId, amd: bool) -> io::Result<u64> {
    use std::os::unix::fs::FileExt;
    let mut path = PathBuf::new();
    numbered_path(root, "", cpu.get(), &mut path);
    path.push("msr");
    let file = std::fs::File::open(path)?;
    let mut bytes = [0; 8];
    if file.read_at(&mut bytes, if amd { 0xc001_02b0 } else { 0x771 })? != 8 {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    Ok(u64::from_le_bytes(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;
    fn cpu(id: usize) -> CpuId {
        CpuId::new(id).unwrap()
    }
    fn put(root: &Path, id: usize, field: &str, value: &str) {
        let path = root.join(format!("cpu{id}/{field}"));
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, value).unwrap();
    }
    #[test]
    fn amd_short_circuit_preserves_disagreement_and_explicit_narrowing() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        put(root, 4, "cpufreq/amd_pstate_prefcore_ranking", "255\n");
        put(root, 4, "acpi_cppc/highest_perf", "bad");
        let mut options = PreferredCoreOptions::new(PriorityPolicy::AmdCachedThenCppc);
        let data = preferred_at(root, root, root, &[cpu(4)], &options).unwrap();
        assert_eq!(data.priority(cpu(4)).unwrap().selected.unwrap().value, 255);
        assert_eq!(data.cpus()[0].cppc, Observation::NotRequested);
        put(root, 4, "acpi_cppc/highest_perf", "300");
        put(root, 4, "cpufreq/amd_pstate_highest_perf", "166");
        options.diagnostics = true;
        let data = preferred_at(root, root, root, &[cpu(4)], &options).unwrap();
        assert_eq!(data.cpus()[0].cppc.value(), Some(&300));
        assert_eq!(
            data.cpus()[0].selected.unwrap().source,
            PrioritySource::AmdCached
        );
        std::fs::remove_file(root.join("cpu4/cpufreq/amd_pstate_prefcore_ranking")).unwrap();
        let data = preferred_at(root, root, root, &[cpu(4)], &options).unwrap();
        assert_eq!(data.cpus()[0].selected.unwrap().value, 44);
        assert_eq!(data.cpus()[0].amd_normalized.value(), Some(&166));
    }
    #[test]
    fn intel_full_cppc_and_missing_fallback_are_distinct() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        put(root, 3, "acpi_cppc/highest_perf", "300");
        put(root, 1, "acpi_cppc/highest_perf", "255");
        let options = PreferredCoreOptions::new(PriorityPolicy::IntelCppcThenHwp);
        let data = preferred_at(root, root, root, &[cpu(3), cpu(1), cpu(7)], &options).unwrap();
        assert_eq!(data.cpus()[0].selected.unwrap().value, 300);
        assert!(data.cpus()[1].selected.is_none());
        assert!(data.cpus()[2].selected.is_none());
        assert_eq!(data.cpus()[1].msr, Observation::NotRequested);
        assert!(matches!(
            data.cpus()[2].cppc,
            Observation::Unavailable(Unavailable {
                reason: UnavailableReason::Missing,
                ..
            })
        ));
    }
    #[test]
    fn raw_inputs_fail_before_io_and_preserve_order() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        assert!(raw_at(root, &[cpu(0), cpu(0)], CpuPerformanceSource::CpuCapacity).is_err());
        assert!(
            raw_at(root, &[], CpuPerformanceSource::CpuCapacity)
                .unwrap()
                .values()
                .is_empty()
        );
        put(root, 9, "cpu_capacity", "0");
        let data = raw_at(root, &[cpu(9), cpu(1)], CpuPerformanceSource::CpuCapacity).unwrap();
        assert_eq!(data.values(), &[(cpu(9), Some(0)), (cpu(1), None)]);
        put(root, 9, "cpu_capacity", "18446744073709551616");
        assert!(raw_at(root, &[cpu(9)], CpuPerformanceSource::CpuCapacity).is_err());
    }
    #[test]
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    fn scheduler_table_is_signed_and_does_not_truncate_unselected_ids() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("sched_core_priority"),
            "CPU #\tPriority\n999999 255\n7 -2\n1 0\n",
        )
        .unwrap();
        assert_eq!(
            discover_x86_core_priorities(dir.path(), &[cpu(1), cpu(7)]).unwrap(),
            [(cpu(1), Some(0)), (cpu(7), Some(-2))]
        );
    }

    #[test]
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    fn intel_positional_msr_fallback_is_eight_bits_and_context_is_read_once() {
        use std::os::unix::fs::FileExt;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        put(root, 1, "acpi_cppc/highest_perf", "255");
        std::fs::write(root.join("cpuinfo"), "processor : 1\nvendor_id : GenuineIntel\nflags : hwp\n\nprocessor : 3\nvendor_id : GenuineIntel\nflags : hwp\n").unwrap();
        for id in [1, 3] {
            let path = root.join(format!("dev/{id}"));
            std::fs::create_dir_all(&path).unwrap();
            let file = std::fs::File::create(path.join("msr")).unwrap();
            file.write_at(&0x1122_33ce_u64.to_le_bytes(), 0x771)
                .unwrap();
        }
        let mut options = PreferredCoreOptions::new(PriorityPolicy::IntelCppcThenHwp);
        options.read_msr = true;
        let (data, reads) = crate::linux_io::counted_reads(|| {
            preferred_at(
                root,
                &root.join("dev"),
                &root.join("cpuinfo"),
                &[cpu(1), cpu(3)],
                &options,
            )
            .unwrap()
        });
        assert_eq!(
            reads
                .iter()
                .filter(|path| **path == root.join("cpuinfo"))
                .count(),
            1
        );
        for row in data.cpus() {
            assert_eq!(row.selected, Some(hint(206, PrioritySource::IntelHwp)));
            assert_eq!(row.msr.value(), Some(&0x1122_33ce));
        }
        assert!(matches!(
            data.cpus()[1].cppc,
            Observation::Unavailable(Unavailable {
                reason: UnavailableReason::Missing,
                ..
            })
        ));
        let file = std::fs::OpenOptions::new()
            .write(true)
            .open(root.join("dev/1/msr"))
            .unwrap();
        file.write_at(&0x100_u64.to_le_bytes(), 0x771).unwrap();
        assert_eq!(
            preferred_at(
                root,
                &root.join("dev"),
                &root.join("cpuinfo"),
                &[cpu(1)],
                &options
            )
            .unwrap()
            .cpus()[0]
                .selected
                .unwrap()
                .value,
            0
        );
        put(root, 1, "acpi_cppc/highest_perf", "300");
        let (data, reads) = crate::linux_io::counted_reads(|| {
            preferred_at(root, root, &root.join("missing-info"), &[cpu(1)], &options).unwrap()
        });
        assert_eq!(reads, [root.join("cpu1/acpi_cppc/highest_perf")]);
        assert_eq!(
            data.cpus()[0].selected,
            Some(hint(300, PrioritySource::IntelCppc))
        );
        assert_eq!(data.cpus()[0].msr, Observation::NotRequested);
    }

    #[test]
    fn default_cached_capture_has_exactly_one_requested_read_per_cpu() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        put(root, 9, "cpufreq/amd_pstate_prefcore_ranking", "231");
        put(root, 4, "cpufreq/amd_pstate_prefcore_ranking", "236");
        let options = PreferredCoreOptions::new(PriorityPolicy::AmdCachedOnly);
        let (_, reads) = crate::linux_io::counted_reads(|| {
            preferred_at(root, root, root, &[cpu(9), cpu(4)], &options).unwrap()
        });
        assert_eq!(
            reads,
            [
                root.join("cpu9/cpufreq/amd_pstate_prefcore_ranking"),
                root.join("cpu4/cpufreq/amd_pstate_prefcore_ranking")
            ]
        );
        let (_, reads) = crate::linux_io::counted_reads(|| {
            assert!(preferred_at(root, root, root, &[cpu(4), cpu(4)], &options).is_err());
            preferred_at(root, root, root, &[], &options).unwrap()
        });
        assert!(reads.is_empty());
    }

    #[test]
    fn raw_capability_masks_match_kernel_field_widths() {
        assert_eq!(amd_highest_performance(0xab_ec_88_44_11), 236);
        assert_eq!(amd_highest_performance(0xce_00_00_00), 206);
        assert_eq!(intel_highest_performance(0x100), 0);
        assert_eq!(intel_highest_performance(0x11_22_33_ce), 206);
    }
}
