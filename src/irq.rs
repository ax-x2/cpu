//! Explicit IRQ observation, pure planning and selected-vector control.
//! Requested, effective and advisory masks are separate. No Drop writes,
//! background audit, irqbalance management, queue-name inference or retry loops.
use crate::device::{DeviceSnapshot, MsiMode, PciIdentity, PciVector};
use crate::{
    AffinityMask, CpuId, DiscoveryLimits, Observation,
    linux_io::{
        Reader, cpu_list, hex_cpu_mask, input, invalid, limit, number, numbered_path, observe,
    },
};
use std::{
    error::Error,
    fmt, fs, io,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

/// Additional explicitly requested fields; requested affinity is always read.
#[derive(Debug, Clone, Copy, Default)]
pub struct IrqFields {
    /// Observe effective routing, when the kernel exposes it.
    pub effective: bool,
    /// Read advisory hexadecimal affinity_hint independently.
    pub hint: bool,
    /// Read IRQ node, retaining -1 as unknown.
    pub node: bool,
    /// Read action names as metadata, never queue IDs.
    pub actions: bool,
}
/// Requested IRQ facts; permission errors do not establish managed status.
#[derive(Debug, Clone)]
pub struct IrqRecord {
    /// Linux IRQ number.
    pub irq: u32,
    /// Requested mask, which can include a pending move.
    pub requested: Observation<AffinityMask>,
    /// Effective mask, independent of requested affinity.
    pub effective: Observation<AffinityMask>,
    /// Advisory mask; an empty hint is not effective routing.
    pub hint: Observation<AffinityMask>,
    /// Reported IRQ NUMA node, if known.
    pub node: Observation<Option<usize>>,
    /// Action metadata, not a verified device queue map.
    pub actions: Observation<String>,
}
/// Frozen sorted IRQ records. Ordinary lookups borrow without I/O/allocation.
#[derive(Debug, Clone)]
pub struct IrqSnapshot {
    rows: Box<[IrqRecord]>,
}
impl IrqSnapshot {
    /// Requested IRQ records in numeric order.
    pub fn irqs(&self) -> &[IrqRecord] {
        &self.rows
    }
    /// Bounded sparse-ID binary search, without an IRQ-sized direct table.
    pub fn irq(&self, irq: u32) -> Option<&IrqRecord> {
        self.rows
            .binary_search_by_key(&irq, |row| row.irq)
            .ok()
            .map(|index| &self.rows[index])
    }
}

/// Captures only explicit IRQs and fields. No ownership or queue mapping is guessed.
pub fn discover_irqs(
    irqs: &[u32],
    fields: IrqFields,
    limits: DiscoveryLimits,
) -> io::Result<IrqSnapshot> {
    irqs_at(
        Path::new("/proc/irq"),
        Path::new("/sys/kernel/irq"),
        irqs,
        fields,
        limits,
    )
}
fn irqs_at(
    proc_root: &Path,
    sys_root: &Path,
    irqs: &[u32],
    fields: IrqFields,
    limits: DiscoveryLimits,
) -> io::Result<IrqSnapshot> {
    if irqs.len() > limits.irqs {
        return Err(limit());
    }
    let mut ids = irqs.to_vec();
    ids.sort_unstable();
    if ids.windows(2).any(|pair| pair[0] == pair[1]) {
        return Err(input());
    }
    let mut reader = Reader::new(limits.metadata_bytes);
    let mut path = PathBuf::new();
    let rows = ids
        .into_iter()
        .map(|irq| read_record(&mut reader, &mut path, proc_root, sys_root, irq, fields))
        .collect();
    Ok(IrqSnapshot { rows })
}
fn read_record(
    reader: &mut Reader,
    path: &mut PathBuf,
    proc_root: &Path,
    sys_root: &Path,
    irq: u32,
    fields: IrqFields,
) -> IrqRecord {
    numbered_path(proc_root, "", irq as usize, path);
    let requested = observe(reader.field(path, "smp_affinity_list", cpu_list));
    let effective = if fields.effective {
        observe(reader.field(path, "effective_affinity_list", cpu_list))
    } else {
        Observation::NotRequested
    };
    let hint = if fields.hint {
        observe(reader.field(path, "affinity_hint", hex_cpu_mask))
    } else {
        Observation::NotRequested
    };
    let node = if fields.node {
        observe(
            reader.field(path, "node", |text| match number::<i32>(text)? {
                -1 => Ok(None),
                id if id >= 0 => Ok(Some(id as usize)),
                _ => Err(invalid()),
            }),
        )
    } else {
        Observation::NotRequested
    };
    let actions = if fields.actions {
        numbered_path(sys_root, "", irq as usize, path);
        observe(reader.field(path, "actions", |text| Ok(text.to_owned())))
    } else {
        Observation::NotRequested
    };
    IrqRecord {
        irq,
        requested,
        effective,
        hint,
        node,
        actions,
    }
}

/// Explicit host audit of numeric proc IRQ directories, bounded during enumeration.
/// Calling this is the opt-in; CPU or device discovery never scans all host IRQs.
pub fn audit_irqs(fields: IrqFields, limits: DiscoveryLimits) -> io::Result<IrqSnapshot> {
    let mut ids = Vec::new();
    for entry in fs::read_dir("/proc/irq")? {
        let entry = entry?;
        let name = entry.file_name();
        if let Some(irq) = name.to_str().and_then(|text| text.parse::<u32>().ok()) {
            if ids.len() == limits.irqs {
                return Err(limit());
            }
            ids.push(irq);
        }
    }
    discover_irqs(&ids, fields, limits)
}

/// One caller-selected vector and singleton CPU target.
#[derive(Debug, Clone, Copy)]
pub struct IrqAssignment {
    /// Explicit Linux IRQ number.
    pub irq: u32,
    /// Explicit target CPU, independent of process worker affinity.
    pub target: CpuId,
}
/// Pure IRQ placement inputs. Protection must contain complete worker core masks.
pub struct IrqPlanRequest<'a> {
    /// Concrete assignments, not all discovered interrupts.
    pub assignments: &'a [IrqAssignment],
    /// Explicit permitted IRQ/housekeeping targets; not a process cpuset.
    pub targets: &'a AffinityMask,
    /// Full protected physical-core membership, e.g. PlacementPlan reservations.
    pub protected_cores: &'a AffinityMask,
}
/// A concrete change could not be planned; no read/write was attempted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IrqPlanError {
    /// More assignments than captured distinct IRQ records.
    TooManyAssignments,
    /// Duplicate vector assignment.
    DuplicateIrq(u32),
    /// Target is outside the caller's IRQ target set.
    TargetNotAllowed(CpuId),
    /// Target is protected, including SMT siblings present in the input mask.
    ProtectedCore(CpuId),
    /// No positive MSI/MSI-X membership in this device snapshot.
    UnknownVector(u32),
    /// Requested baseline was absent or empty.
    MissingBaseline(u32),
}
impl fmt::Display for IrqPlanError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?}")
    }
}
impl Error for IrqPlanError {}

/// Inspectable immutable selected-vector change. It owns its original baseline.
#[derive(Debug, Clone)]
pub struct IrqChange {
    identity: PciIdentity,
    vector: PciVector,
    target: AffinityMask,
    baseline: AffinityMask,
    actions: Observation<String>,
}
impl IrqChange {
    /// Concrete vector selected by the caller.
    pub fn irq(&self) -> u32 {
        self.vector.irq
    }
    /// Prepared singleton target mask.
    pub fn target(&self) -> &AffinityMask {
        &self.target
    }
    /// Original requested mask, not historical effective routing.
    pub fn original_requested(&self) -> &AffinityMask {
        &self.baseline
    }
    /// Captured device identity evidence.
    pub fn device(&self) -> &PciIdentity {
        &self.identity
    }
}
/// Frozen sequence of explicit changes. Iteration and Drop never perform writes.
#[derive(Debug, Clone)]
pub struct IrqPlan {
    changes: Box<[IrqChange]>,
}
impl IrqPlan {
    /// Borrowed caller-ordered changes; apply one explicitly at a time.
    pub fn changes(&self) -> &[IrqChange] {
        &self.changes
    }
}

/// Plans only positively mapped MSI/MSI-X singleton changes. Kernel write
/// validation remains authoritative; this does not prove vectors are movable.
pub fn plan_irqs(
    device: &DeviceSnapshot,
    irqs: &IrqSnapshot,
    request: &IrqPlanRequest<'_>,
) -> Result<IrqPlan, IrqPlanError> {
    if request.assignments.len() > irqs.irqs().len() {
        return Err(IrqPlanError::TooManyAssignments);
    }
    let mut ids: Vec<_> = request
        .assignments
        .iter()
        .map(|assignment| assignment.irq)
        .collect();
    ids.sort_unstable();
    if let Some(pair) = ids.windows(2).find(|pair| pair[0] == pair[1]) {
        return Err(IrqPlanError::DuplicateIrq(pair[0]));
    }
    let mut changes = Vec::with_capacity(request.assignments.len());
    for assignment in request.assignments {
        if !request.targets.contains(assignment.target) {
            return Err(IrqPlanError::TargetNotAllowed(assignment.target));
        }
        if request.protected_cores.contains(assignment.target) {
            return Err(IrqPlanError::ProtectedCore(assignment.target));
        }
        let vector = device
            .vectors
            .value()
            .and_then(|vectors| {
                vectors
                    .binary_search_by_key(&assignment.irq, |vector| vector.irq)
                    .ok()
                    .map(|index| vectors[index])
            })
            .ok_or(IrqPlanError::UnknownVector(assignment.irq))?;
        let record = irqs
            .irq(assignment.irq)
            .ok_or(IrqPlanError::MissingBaseline(assignment.irq))?;
        let baseline = record
            .requested
            .value()
            .filter(|mask| mask.iter().next().is_some())
            .ok_or(IrqPlanError::MissingBaseline(assignment.irq))?;
        let mut target = AffinityMask::new();
        target.insert(assignment.target);
        changes.push(IrqChange {
            identity: device.identity().clone(),
            vector,
            target,
            baseline: *baseline,
            actions: record.actions.clone(),
        });
    }
    Ok(IrqPlan {
        changes: changes.into_boxed_slice(),
    })
}

/// Observation after one explicit write or recheck; no convergence loop runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VerificationState {
    /// Both requested and effective matched at their read-back times.
    VerifiedAtReadback,
    /// A mask differs or a required requested observation was unavailable.
    PendingOrMismatch,
    /// Requested matches but effective routing is unavailable.
    EffectiveUnknown,
}
/// Independent read-back observations and classification.
#[derive(Debug, Clone)]
pub struct IrqVerification {
    /// Classification at read time, not a lasting routing guarantee.
    pub state: VerificationState,
    /// Requested observation.
    pub requested: Observation<AffinityMask>,
    /// Effective observation, never replaced by requested affinity.
    pub effective: Observation<AffinityMask>,
}
/// Outcome of the single write attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteOutcome {
    /// Full text was accepted by the write syscall.
    Complete,
    /// A failed/short write is not assumed to have left routing unchanged.
    Indeterminate,
}
/// Preserved state for explicit recheck/restoration, including possible mutation.
#[derive(Debug, Clone)]
pub struct IrqReceipt {
    change: IrqChange,
    last_requested: AffinityMask,
    /// Single write outcome, also retained in an error receipt.
    pub write: WriteOutcome,
    /// Any obtained read-back, including partial failure observations.
    /// Absent when the record read itself failed or was not reached.
    pub verification: Option<IrqVerification>,
}
impl IrqReceipt {
    /// Original identity, target and restore baseline.
    pub fn change(&self) -> &IrqChange {
        &self.change
    }
    /// Mask last attempted by this receipt, including a restore attempt.
    pub fn last_requested(&self) -> &AffinityMask {
        &self.last_requested
    }
}
/// Failure before or after a possibly mutating operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IrqApplyFailure {
    /// A required pre-write identity/baseline observation failed.
    PrecheckRead,
    /// Device, allocated vector or captured actions changed.
    IdentityChanged,
    /// Another actor changed requested affinity; no write was attempted.
    BaselineConflict,
    /// The explicit write failed or was short; retain its receipt.
    Write,
    /// A write completed but a required read-back failed.
    Readback,
}
/// Failure before or after a possibly mutating operation.
#[derive(Debug)]
pub struct IrqApplyError {
    /// Stable classification without parsing error messages.
    pub kind: IrqApplyFailure,
    /// Original I/O/policy failure.
    pub error: io::Error,
    /// Present once the explicit write operation began, including failures
    /// opening/writing the proc file or reading back its result.
    pub receipt: Option<Box<IrqReceipt>>,
}
impl fmt::Display for IrqApplyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.error.fmt(f)
    }
}
impl Error for IrqApplyError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        Some(&self.error)
    }
}

trait ControlIo {
    fn device_vector(&mut self, path: &Path, irq: u32) -> io::Result<(PciIdentity, MsiMode)>;
    fn irq(&mut self, irq: u32, fields: IrqFields) -> io::Result<IrqRecord>;
    fn write(&mut self, irq: u32, mask: &AffinityMask) -> io::Result<()>;
}
struct HostIo {
    limits: DiscoveryLimits,
}
impl ControlIo for HostIo {
    fn device_vector(&mut self, path: &Path, irq: u32) -> io::Result<(PciIdentity, MsiMode)> {
        crate::device::vector_identity(path, irq, self.limits)
    }
    fn irq(&mut self, irq: u32, fields: IrqFields) -> io::Result<IrqRecord> {
        Ok(read_record(
            &mut Reader::new(self.limits.metadata_bytes),
            &mut PathBuf::new(),
            Path::new("/proc/irq"),
            Path::new("/sys/kernel/irq"),
            irq,
            fields,
        ))
    }
    fn write(&mut self, irq: u32, mask: &AffinityMask) -> io::Result<()> {
        use std::{fmt::Write, os::fd::AsRawFd};
        let mut path = PathBuf::new();
        numbered_path(Path::new("/proc/irq"), "", irq as usize, &mut path);
        path.push("smp_affinity_list");
        let file = fs::OpenOptions::new().write(true).open(path)?;
        let mut text = String::new();
        for (index, cpu) in mask.iter().enumerate() {
            if index > 0 {
                text.push(',');
            }
            write!(text, "{}", cpu.get()).unwrap();
        }
        // IrqChange construction validates its nonempty original and singleton
        // target masks once. Restore only reuses that validated original.
        text.push('\n');
        // One Linux write, no write_all/EINTR/short-write retry or file creation.
        // SAFETY: the owned file keeps its fd live; text is initialized and valid
        // for exactly text.len() bytes throughout this synchronous call.
        let count = unsafe { libc::write(file.as_raw_fd(), text.as_ptr().cast(), text.len()) };
        if count < 0 {
            Err(io::Error::last_os_error())
        } else if count as usize != text.len() {
            Err(io::ErrorKind::WriteZero.into())
        } else {
            Ok(())
        }
    }
}

fn precheck(
    io: &mut impl ControlIo,
    change: &IrqChange,
    expected: &AffinityMask,
) -> Result<(), (IrqApplyFailure, io::Error)> {
    let read_error = |error| (IrqApplyFailure::PrecheckRead, error);
    let (identity, mode) = io
        .device_vector(change.identity.path(), change.irq())
        .map_err(read_error)?;
    if identity != change.identity || mode != change.vector.mode {
        return Err((
            IrqApplyFailure::IdentityChanged,
            io::Error::other("IRQ device/vector identity changed"),
        ));
    }
    let actions = matches!(change.actions, Observation::Value(_));
    let current = io
        .irq(
            change.irq(),
            IrqFields {
                actions,
                ..IrqFields::default()
            },
        )
        .map_err(read_error)?;
    if let Observation::Unavailable(error) = current.requested {
        return Err(read_error(observation_error(error)));
    }
    if actions {
        if let Observation::Unavailable(error) = current.actions {
            return Err(read_error(observation_error(error)));
        }
        if current.actions != change.actions {
            return Err((
                IrqApplyFailure::IdentityChanged,
                io::Error::other("IRQ actions changed"),
            ));
        }
    }
    if current.requested.value() != Some(expected) {
        return Err((
            IrqApplyFailure::BaselineConflict,
            io::Error::other("IRQ baseline conflict"),
        ));
    }
    Ok(())
}
fn verification(record: IrqRecord, expected: &AffinityMask) -> IrqVerification {
    let state = if record.requested.value() != Some(expected) {
        VerificationState::PendingOrMismatch
    } else {
        match record.effective.value() {
            Some(actual) if actual == expected => VerificationState::VerifiedAtReadback,
            Some(_) => VerificationState::PendingOrMismatch,
            None => VerificationState::EffectiveUnknown,
        }
    };
    IrqVerification {
        state,
        requested: record.requested,
        effective: record.effective,
    }
}
fn verification_error(result: &IrqVerification) -> Option<io::Error> {
    if let Observation::Unavailable(error) = result.requested {
        return Some(observation_error(error));
    }
    // Keep partial observations in receipts even if the effective read failed.
    if let Observation::Unavailable(error) = result.effective {
        if error.reason != crate::UnavailableReason::Missing
            && error.reason != crate::UnavailableReason::Unsupported
        {
            return Some(observation_error(error));
        }
    }
    None
}
fn observation_error(error: crate::Unavailable) -> io::Error {
    error
        .raw_os_error
        .map(io::Error::from_raw_os_error)
        .unwrap_or_else(|| {
            io::Error::other(format!("unavailable IRQ observation: {:?}", error.reason))
        })
}
fn write_with(
    io: &mut impl ControlIo,
    mut receipt: IrqReceipt,
) -> Result<IrqReceipt, IrqApplyError> {
    if let Err(error) = io.write(receipt.change.irq(), &receipt.last_requested) {
        return Err(IrqApplyError {
            kind: IrqApplyFailure::Write,
            error,
            receipt: Some(Box::new(receipt)),
        });
    }
    receipt.write = WriteOutcome::Complete;
    match io
        .irq(
            receipt.change.irq(),
            IrqFields {
                effective: true,
                ..IrqFields::default()
            },
        )
        .map(|row| verification(row, &receipt.last_requested))
    {
        Ok(result) => {
            let error = verification_error(&result);
            receipt.verification = Some(result);
            match error {
                Some(error) => Err(IrqApplyError {
                    kind: IrqApplyFailure::Readback,
                    error,
                    receipt: Some(Box::new(receipt)),
                }),
                None => Ok(receipt),
            }
        }
        Err(error) => Err(IrqApplyError {
            kind: IrqApplyFailure::Readback,
            error,
            receipt: Some(Box::new(receipt)),
        }),
    }
}
fn apply_with(io: &mut impl ControlIo, change: &IrqChange) -> Result<IrqReceipt, IrqApplyError> {
    precheck(io, change, &change.baseline).map_err(|(kind, error)| IrqApplyError {
        kind,
        error,
        receipt: None,
    })?;
    write_with(
        io,
        IrqReceipt {
            change: change.clone(),
            last_requested: change.target,
            write: WriteOutcome::Indeterminate,
            verification: None,
        },
    )
}

/// Explicitly applies ONE selected vector, with identity/baseline comparison,
/// one write and one requested/effective read-back pass. No retries or rollback.
/// Managed/permission/online errors are decided by Linux. No default test calls this.
pub fn apply_irq_change(change: &IrqChange) -> Result<IrqReceipt, IrqApplyError> {
    apply_with(
        &mut HostIo {
            limits: DiscoveryLimits::default(),
        },
        change,
    )
}

/// Checks identity and captures routing once; never sleeps or writes.
pub fn recheck_irq(receipt: &IrqReceipt) -> io::Result<IrqVerification> {
    recheck_with(
        &mut HostIo {
            limits: DiscoveryLimits::default(),
        },
        receipt,
    )
}
fn recheck_with(io: &mut impl ControlIo, receipt: &IrqReceipt) -> io::Result<IrqVerification> {
    let (identity, mode) =
        io.device_vector(receipt.change.identity.path(), receipt.change.irq())?;
    if identity != receipt.change.identity || mode != receipt.change.vector.mode {
        return Err(io::Error::other("IRQ identity changed"));
    }
    let actions = matches!(receipt.change.actions, Observation::Value(_));
    let record = io.irq(
        receipt.change.irq(),
        IrqFields {
            effective: true,
            actions,
            ..IrqFields::default()
        },
    )?;
    if actions {
        if let Observation::Unavailable(error) = record.actions {
            return Err(observation_error(error));
        }
        if record.actions != receipt.change.actions {
            return Err(io::Error::other("IRQ actions changed"));
        }
    }
    let result = verification(record, &receipt.last_requested);
    match verification_error(&result) {
        Some(error) => Err(error),
        None => Ok(result),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device::{DeviceFields, discover_pci_device};
    use crate::{Unavailable, UnavailableReason};
    fn mask(text: &str) -> AffinityMask {
        cpu_list(text).unwrap()
    }
    struct FixtureIo {
        device: DeviceSnapshot,
        record: IrqRecord,
        writes: usize,
        pending: bool,
        missing: bool,
        fail_read: bool,
        write_error: Option<i32>,
        short_write: bool,
    }
    impl ControlIo for FixtureIo {
        fn device_vector(&mut self, _: &Path, irq: u32) -> io::Result<(PciIdentity, MsiMode)> {
            let mode = self
                .device
                .vectors
                .value()
                .and_then(|values| values.iter().find(|value| value.irq == irq))
                .map(|value| value.mode)
                .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))?;
            Ok((self.device.identity().clone(), mode))
        }
        fn irq(&mut self, _: u32, fields: IrqFields) -> io::Result<IrqRecord> {
            let mut row = self.record.clone();
            if fields.effective && self.writes > 0 {
                if self.fail_read {
                    row.effective = Observation::Unavailable(Unavailable {
                        reason: UnavailableReason::Io,
                        raw_os_error: Some(libc::EIO),
                    });
                }
                if self.missing {
                    row.effective = Observation::Unavailable(Unavailable {
                        reason: UnavailableReason::Missing,
                        raw_os_error: Some(libc::ENOENT),
                    });
                }
            }
            Ok(row)
        }
        fn write(&mut self, _: u32, value: &AffinityMask) -> io::Result<()> {
            self.writes += 1;
            if let Some(errno) = self.write_error {
                return Err(io::Error::from_raw_os_error(errno));
            }
            self.record.requested = Observation::Value(*value);
            if self.short_write {
                return Err(io::ErrorKind::WriteZero.into());
            }
            if !self.pending {
                self.record.effective = Observation::Value(*value);
            }
            Ok(())
        }
    }
    fn fixture() -> (FixtureIo, IrqChange) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("0000:01:00.0");
        fs::create_dir_all(path.join("msi_irqs")).unwrap();
        for (name, value) in [
            ("vendor", "0x1234"),
            ("device", "0x5678"),
            ("msi_irqs/11", "msix"),
        ] {
            fs::write(path.join(name), value).unwrap();
        }
        let device = discover_pci_device(
            &path,
            DeviceFields {
                irqs: true,
                ..DeviceFields::default()
            },
            DiscoveryLimits::default(),
        )
        .unwrap();
        let record = IrqRecord {
            irq: 11,
            requested: Observation::Value(mask("0-3")),
            effective: Observation::Value(mask("2")),
            hint: Observation::Value(mask("")),
            node: Observation::Value(None),
            actions: Observation::Value("driver-rx".into()),
        };
        let snapshot = IrqSnapshot {
            rows: vec![record.clone()].into_boxed_slice(),
        };
        let assignments = [IrqAssignment {
            irq: 11,
            target: CpuId::new(1).unwrap(),
        }];
        let plan = plan_irqs(
            &device,
            &snapshot,
            &IrqPlanRequest {
                assignments: &assignments,
                targets: &mask("1"),
                protected_cores: &mask("0,2"),
            },
        )
        .unwrap();
        let change = plan.changes()[0].clone();
        (
            FixtureIo {
                device,
                record,
                writes: 0,
                pending: false,
                missing: false,
                fail_read: false,
                write_error: None,
                short_write: false,
            },
            change,
        )
    }
    #[test]
    fn selected_write_and_explicit_restore_preserve_original_mask() {
        let (mut backend, change) = fixture();
        assert_eq!(backend.writes, 0);
        let receipt = apply_with(&mut backend, &change).unwrap();
        assert_eq!(backend.writes, 1);
        assert_eq!(receipt.write, WriteOutcome::Complete);
        assert_eq!(
            receipt.verification.as_ref().unwrap().state,
            VerificationState::VerifiedAtReadback
        );
        assert_eq!(
            recheck_with(&mut backend, &receipt).unwrap().state,
            VerificationState::VerifiedAtReadback
        );
        assert_eq!(backend.writes, 1);
        let restored = restore_with(&mut backend, &receipt).unwrap();
        assert_eq!(backend.writes, 2);
        assert_eq!(restored.last_requested(), &mask("0-3"));
        drop(restored);
        drop(receipt);
        drop(change);
        assert_eq!(backend.writes, 2);
    }
    #[test]
    fn write_success_then_read_failure_retains_receipt_and_partial_observations() {
        let (mut backend, change) = fixture();
        backend.fail_read = true;
        let failure = apply_with(&mut backend, &change).unwrap_err();
        assert_eq!(failure.error.raw_os_error(), Some(libc::EIO));
        let receipt = failure.receipt.unwrap();
        assert_eq!(receipt.write, WriteOutcome::Complete);
        assert_eq!(backend.writes, 1);
        assert_eq!(
            receipt.verification.as_ref().unwrap().requested.value(),
            Some(&mask("1"))
        );
        assert_eq!(receipt.change().original_requested(), &mask("0-3"));
        backend.fail_read = false;
        assert_eq!(
            restore_with(&mut backend, &receipt)
                .unwrap()
                .last_requested(),
            &mask("0-3")
        );
    }
    #[test]
    fn pending_missing_and_denied_states_are_not_conflated() {
        let (mut backend, change) = fixture();
        backend.pending = true;
        let receipt = apply_with(&mut backend, &change).unwrap();
        assert_eq!(
            receipt.verification.unwrap().state,
            VerificationState::PendingOrMismatch
        );
        assert_eq!(backend.writes, 1);
        let (mut backend, change) = fixture();
        backend.missing = true;
        assert_eq!(
            apply_with(&mut backend, &change)
                .unwrap()
                .verification
                .unwrap()
                .state,
            VerificationState::EffectiveUnknown
        );
        let (mut backend, change) = fixture();
        backend.write_error = Some(libc::EPERM);
        let failure = apply_with(&mut backend, &change).unwrap_err();
        assert_eq!(failure.error.raw_os_error(), Some(libc::EPERM));
        assert_eq!(failure.receipt.unwrap().write, WriteOutcome::Indeterminate);
        assert_eq!(backend.writes, 1);
    }
    #[test]
    fn short_write_conflicts_and_vector_reuse_never_trigger_retries_or_rollback() {
        let (mut backend, change) = fixture();
        backend.short_write = true;
        let failure = apply_with(&mut backend, &change).unwrap_err();
        assert_eq!(backend.writes, 1);
        assert_eq!(failure.receipt.unwrap().write, WriteOutcome::Indeterminate);
        let (mut backend, change) = fixture();
        backend.record.requested = Observation::Value(mask("3"));
        assert!(
            apply_with(&mut backend, &change)
                .unwrap_err()
                .receipt
                .is_none()
        );
        assert_eq!(backend.writes, 0);
        let (mut backend, change) = fixture();
        let receipt = apply_with(&mut backend, &change).unwrap();
        backend.record.requested = Observation::Value(mask("3"));
        assert!(restore_with(&mut backend, &receipt).is_err());
        assert_eq!(backend.writes, 1);
        backend.device.vectors = Observation::Value(Box::new([]));
        assert!(recheck_with(&mut backend, &receipt).is_err());
        assert_eq!(backend.writes, 1);
    }

    #[test]
    fn failed_precheck_reads_preserve_errno_and_are_not_conflicts() {
        let (mut backend, change) = fixture();
        backend.record.requested = Observation::Unavailable(Unavailable {
            reason: UnavailableReason::PermissionDenied,
            raw_os_error: Some(libc::EACCES),
        });
        let failure = apply_with(&mut backend, &change).unwrap_err();
        assert_eq!(failure.kind, IrqApplyFailure::PrecheckRead);
        assert_eq!(failure.error.raw_os_error(), Some(libc::EACCES));
        assert!(failure.receipt.is_none());
        assert_eq!(backend.writes, 0);
        let (mut backend, change) = fixture();
        backend.record.requested = Observation::Value(mask("3"));
        assert_eq!(
            apply_with(&mut backend, &change).unwrap_err().kind,
            IrqApplyFailure::BaselineConflict
        );
        assert_eq!(backend.writes, 0);
    }
    #[test]
    fn planning_protects_siblings_and_does_not_move_unmapped_or_legacy_vectors() {
        let (backend, _) = fixture();
        let snapshot = IrqSnapshot {
            rows: vec![backend.record].into_boxed_slice(),
        };
        let assignment = [IrqAssignment {
            irq: 11,
            target: CpuId::new(1).unwrap(),
        }];
        let request = IrqPlanRequest {
            assignments: &assignment,
            targets: &mask("0-3"),
            protected_cores: &mask("1,5"),
        };
        assert_eq!(
            plan_irqs(&backend.device, &snapshot, &request).unwrap_err(),
            IrqPlanError::ProtectedCore(CpuId::new(1).unwrap())
        );
        let mut device = backend.device;
        device.vectors = Observation::Value(Box::new([]));
        device.legacy_irq = Observation::Value(11);
        assert_eq!(
            plan_irqs(
                &device,
                &snapshot,
                &IrqPlanRequest {
                    assignments: &assignment,
                    targets: &mask("1"),
                    protected_cores: &mask("")
                }
            )
            .unwrap_err(),
            IrqPlanError::UnknownVector(11)
        );
    }
    #[test]
    fn requested_effective_and_hint_are_independent_and_unrequested_files_are_not_read() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir(root.join("11")).unwrap();
        fs::write(root.join("11/smp_affinity_list"), "0-3").unwrap();
        fs::write(root.join("11/effective_affinity_list"), "2").unwrap();
        fs::write(root.join("11/affinity_hint"), "0").unwrap();
        let (data, reads) = crate::linux_io::counted_reads(|| {
            irqs_at(
                root,
                root,
                &[11],
                IrqFields::default(),
                DiscoveryLimits::default(),
            )
            .unwrap()
        });
        assert_eq!(reads, [root.join("11/smp_affinity_list")]);
        assert_eq!(data.irq(11).unwrap().effective, Observation::NotRequested);
        let data = irqs_at(
            root,
            root,
            &[11],
            IrqFields {
                effective: true,
                hint: true,
                ..IrqFields::default()
            },
            DiscoveryLimits::default(),
        )
        .unwrap();
        let row = data.irq(11).unwrap();
        assert_eq!(row.requested.value(), Some(&mask("0-3")));
        assert_eq!(row.effective.value(), Some(&mask("2")));
        assert_eq!(row.hint.value(), Some(&mask("")));
    }
    #[test]
    fn counters_use_sparse_headers_and_preserve_resets_metadata_and_missing_rows() {
        let options = CounterOptions {
            irqs: &[11, 12],
            summaries: true,
            softirqs: false,
        };
        let limits = DiscoveryLimits::default();
        let before = parse_counters(
            "CPU2 CPU7\n11: 9 20 chip action\n12: 1 2 other\nNMI: 2 3 Non-maskable\n",
            &options,
            false,
            limits,
        )
        .unwrap();
        let after = parse_counters(
            "CPU2 CPU7\n11: 8 25 chip action\nNMI: 3 4 Changed label\n",
            &options,
            false,
            limits,
        )
        .unwrap();
        let mut rows = Vec::new();
        diff_table(&before, &after, &mut rows);
        assert_eq!(
            before.cpus.as_ref(),
            [CpuId::new(2).unwrap(), CpuId::new(7).unwrap()]
        );
        assert_eq!(
            rows[0].counts.as_ref(),
            [CounterChange::Decreased, CounterChange::Delta(5)]
        );
        assert_eq!(rows[1].state, CounterRowState::Removed);
        assert_eq!(rows[2].state, CounterRowState::Changed);
        let changed = parse_counters(
            "CPU2 CPU8\n11: 10 30 chip action\n",
            &options,
            false,
            limits,
        )
        .unwrap();
        rows.clear();
        diff_table(&before, &changed, &mut rows);
        assert_eq!(rows[0].state, CounterRowState::Changed);
        assert!(parse_counters("CPU2 CPU7\n11: 1 chip\n", &options, false, limits).is_err());
        assert!(
            parse_counters(
                "CPU2\n11: 1 chip\n12: 2 chip\n",
                &options,
                false,
                DiscoveryLimits { irqs: 1, ..limits }
            )
            .is_err()
        );
    }
}
fn restore_with(
    io: &mut impl ControlIo,
    receipt: &IrqReceipt,
) -> Result<IrqReceipt, IrqApplyError> {
    precheck(io, &receipt.change, &receipt.last_requested).map_err(|(kind, error)| {
        IrqApplyError {
            kind,
            error,
            receipt: None,
        }
    })?;
    let mut next = receipt.clone();
    next.last_requested = receipt.change.baseline;
    next.write = WriteOutcome::Indeterminate;
    next.verification = None;
    write_with(io, next)
}
/// Conditionally restores the saved requested mask once, retaining a new receipt.
/// External baseline/identity conflicts abort before writing. This is best-effort,
/// not compare-and-swap or restoration of a historical effective CPU.
pub fn restore_irq(receipt: &IrqReceipt) -> Result<IrqReceipt, IrqApplyError> {
    restore_with(
        &mut HostIo {
            limits: DiscoveryLimits::default(),
        },
        receipt,
    )
}

/// Counter identity; summary/softirq names are never guessed device ownership.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum CounterId {
    /// Numeric Linux vector.
    Irq(u32),
    /// Architecture aggregate such as NMI/LOC.
    Summary(String),
    /// Aggregate softirq class such as NET_RX.
    Softirq(String),
}
/// One counter row and the remaining kernel label metadata.
#[derive(Debug, Clone)]
pub struct CounterRow {
    /// Numeric IRQ or aggregate identity.
    pub id: CounterId,
    /// Column values in the table's actual CPU-header order.
    pub counts: Box<[u64]>,
    /// Remaining chip/actions metadata, not a queue mapping.
    pub label: String,
}
/// A proc table with its own CPU header. Borrowed access allocates nothing.
#[derive(Debug, Clone)]
pub struct CounterTable {
    /// Actual sparse CPU identities in column order.
    pub cpus: Box<[CpuId]>,
    /// Requested rows in identity order.
    pub rows: Box<[CounterRow]>,
}
/// Timestamped explicit capture; constructing one does not sleep or start traffic.
#[derive(Debug, Clone)]
pub struct CounterSnapshot {
    /// Capture time before reads, not an atomic per-row timestamp.
    pub captured: Instant,
    /// Requested hardware/summary rows.
    pub interrupts: CounterTable,
    /// Optional aggregate softirq table.
    pub softirqs: Observation<CounterTable>,
}
/// Explicit filter; an empty list captures no numeric rows, not the entire host.
pub struct CounterOptions<'a> {
    /// Selected numeric vectors.
    pub irqs: &'a [u32],
    /// Include architecture summary rows.
    pub summaries: bool,
    /// Capture /proc/softirqs aggregates too.
    pub softirqs: bool,
}

fn parse_counters(
    text: &str,
    options: &CounterOptions<'_>,
    soft: bool,
    limits: DiscoveryLimits,
) -> io::Result<CounterTable> {
    let mut lines = text.lines();
    let cpus: Vec<_> = lines
        .next()
        .ok_or_else(invalid)?
        .split_ascii_whitespace()
        .map(|field| {
            let id = number(field.strip_prefix("CPU").ok_or_else(invalid)?)?;
            CpuId::new(id).map_err(|_| invalid())
        })
        .collect::<io::Result<_>>()?;
    crate::linux_io::validate_cpus(&cpus)?;
    if cpus.is_empty() {
        return Err(invalid());
    }
    let mut rows = Vec::new();
    for line in lines {
        let (name, rest) = line.split_once(':').ok_or_else(invalid)?;
        let name = name.trim();
        let id = match name.parse::<u32>() {
            Ok(irq) if !soft && options.irqs.contains(&irq) => CounterId::Irq(irq),
            Ok(_) if !soft => continue,
            _ if soft => CounterId::Softirq(name.into()),
            _ if options.summaries => CounterId::Summary(name.into()),
            _ => continue,
        };
        if rows.len() == limits.irqs {
            return Err(limit());
        }
        let mut rest = rest.trim_start();
        let mut counts = Vec::with_capacity(cpus.len());
        for _ in &cpus {
            let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
            counts.push(number(&rest[..end])?);
            rest = rest[end..].trim_start();
        }
        rows.push(CounterRow {
            id,
            counts: counts.into_boxed_slice(),
            label: rest.into(),
        });
    }
    rows.sort_unstable_by(|a, b| a.id.cmp(&b.id));
    if rows.windows(2).any(|pair| pair[0].id == pair[1].id) {
        return Err(invalid());
    }
    Ok(CounterTable {
        cpus: cpus.into_boxed_slice(),
        rows: rows.into_boxed_slice(),
    })
}
/// One explicit bounded read per requested proc table. Counts are arrivals,
/// not execution cost, device-to-queue mapping or proof of CPU isolation.
pub fn read_irq_counters(
    options: &CounterOptions<'_>,
    limits: DiscoveryLimits,
) -> io::Result<CounterSnapshot> {
    if options.irqs.len() > limits.irqs {
        return Err(limit());
    }
    let captured = Instant::now();
    let mut reader = Reader::new(limits.counter_bytes);
    let interrupts = reader.read(Path::new("/proc/interrupts"), |text| {
        parse_counters(text, options, false, limits)
    })?;
    let softirqs = if options.softirqs {
        observe(reader.read(Path::new("/proc/softirqs"), |text| {
            parse_counters(text, options, true, limits)
        }))
    } else {
        Observation::NotRequested
    };
    Ok(CounterSnapshot {
        captured,
        interrupts,
        softirqs,
    })
}

/// A counter decreased; no unsigned wrap or fabricated event count is reported.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CounterChange {
    /// Nonnegative observed delta.
    Delta(u64),
    /// Wrap/reset/change cannot be distinguished from these samples alone.
    Decreased,
}
/// Whether a row can be compared under the observed headers and labels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CounterRowState {
    /// Header and label match; individual counter decreases are still explicit.
    Comparable,
    /// CPU header or metadata changed, invalidating deltas.
    Changed,
    /// Row appeared in the later selected observations.
    Added,
    /// Row disappeared from later selected observations.
    Removed,
}
/// Observed row differences; not a guarantee that undetectable IRQ reuse did not occur.
#[derive(Debug, Clone)]
pub struct CounterDelta {
    /// IRQ or aggregate identity.
    pub id: CounterId,
    /// Header/label availability result.
    pub state: CounterRowState,
    /// Per-CPU deltas only for comparable rows.
    pub counts: Box<[CounterChange]>,
}
/// Pure comparison result; divide deltas by elapsed time explicitly for rates.
#[derive(Debug, Clone)]
pub struct ActivityReport {
    /// Time between capture starts; reads were not simultaneous.
    pub elapsed: Duration,
    /// CPU columns for numeric/summary interrupt deltas.
    pub interrupt_cpus: Box<[CpuId]>,
    /// CPU columns for softirq deltas, only when both captures were available.
    pub softirq_cpus: Option<Box<[CpuId]>>,
    /// Interrupt and optional softirq row comparisons.
    pub rows: Box<[CounterDelta]>,
}
fn diff_table(before: &CounterTable, after: &CounterTable, output: &mut Vec<CounterDelta>) {
    let (mut left, mut right) = (0, 0);
    while left < before.rows.len() || right < after.rows.len() {
        let a = before.rows.get(left);
        let b = after.rows.get(right);
        let ordering = match (a, b) {
            (Some(a), Some(b)) => a.id.cmp(&b.id),
            (Some(_), None) => std::cmp::Ordering::Less,
            _ => std::cmp::Ordering::Greater,
        };
        let delta = match ordering {
            std::cmp::Ordering::Less => {
                left += 1;
                CounterDelta {
                    id: a.unwrap().id.clone(),
                    state: CounterRowState::Removed,
                    counts: Box::new([]),
                }
            }
            std::cmp::Ordering::Greater => {
                right += 1;
                CounterDelta {
                    id: b.unwrap().id.clone(),
                    state: CounterRowState::Added,
                    counts: Box::new([]),
                }
            }
            std::cmp::Ordering::Equal => {
                left += 1;
                right += 1;
                let a = a.unwrap();
                let b = b.unwrap();
                let comparable = before.cpus == after.cpus
                    && a.label == b.label
                    && a.counts.len() == before.cpus.len()
                    && b.counts.len() == after.cpus.len();
                CounterDelta {
                    id: a.id.clone(),
                    state: if comparable {
                        CounterRowState::Comparable
                    } else {
                        CounterRowState::Changed
                    },
                    counts: if comparable {
                        a.counts
                            .iter()
                            .zip(b.counts.iter())
                            .map(|(&a, &b)| {
                                b.checked_sub(a)
                                    .map(CounterChange::Delta)
                                    .unwrap_or(CounterChange::Decreased)
                            })
                            .collect()
                    } else {
                        Box::new([])
                    },
                }
            }
        };
        output.push(delta);
    }
}
/// Pure cold delta computation with no clock read, I/O, sleep or unsigned wrap.
/// Softirq comparison requires both explicitly captured tables to be available.
pub fn diff_irq_counters(
    before: &CounterSnapshot,
    after: &CounterSnapshot,
) -> io::Result<ActivityReport> {
    let elapsed = after
        .captured
        .checked_duration_since(before.captured)
        .filter(|value| !value.is_zero())
        .ok_or_else(input)?;
    let mut rows = Vec::new();
    diff_table(&before.interrupts, &after.interrupts, &mut rows);
    match (&before.softirqs, &after.softirqs) {
        (Observation::NotRequested, Observation::NotRequested) => {}
        (Observation::Value(a), Observation::Value(b)) => diff_table(a, b, &mut rows),
        (Observation::Unavailable(error), _) | (_, Observation::Unavailable(error)) => {
            return Err(observation_error(*error));
        }
        _ => return Err(input()),
    }
    Ok(ActivityReport {
        elapsed,
        interrupt_cpus: before.interrupts.cpus.clone(),
        softirq_cpus: before.softirqs.value().map(|table| table.cpus.clone()),
        rows: rows.into_boxed_slice(),
    })
}
