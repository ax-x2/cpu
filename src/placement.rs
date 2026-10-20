//! Pure cold worker selection. This is an explicit ordinal/locality policy,
//! not Linux's scheduler or a measurement of application performance.
use crate::performance::{PreferredCoreHint, PreferredCoreSnapshot};
use crate::{AffinityMask, CpuId, SystemTopology, affinity::CPU_SETSIZE};
use std::{error::Error, fmt, sync::Arc};

/// LLC grouping policy for cooperating workers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LlcPolicy {
    /// Multiple workers must fit one known data LLC.
    SameLlcRequired,
    /// Explicitly permit multiple or unknown LLCs.
    AnyLlc,
}
/// Treatment of unavailable preferred hints.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MissingHintPolicy {
    /// Every otherwise eligible CPU must have a comparable hint.
    RequireKnown,
    /// Ignore all hint values and return an explicitly unranked selection.
    TopologyOnly,
}
/// Strict NUMA eligibility, without invented device locality.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NumaConstraint {
    /// No NUMA restriction.
    Any,
    /// Require this actual node ID.
    Node(usize),
    /// Require a device's reported node; unknown is an error.
    Device(Option<usize>),
}
/// Borrowed setup inputs. No discovery or host changes occur in planning.
pub struct PlanRequest<'a> {
    /// Positive number of distinct physical cores.
    pub workers: usize,
    /// Explicit CPU eligibility, captured before narrowing affinity.
    pub candidates: &'a [CpuId],
    /// Any reserved bit excludes its whole physical core.
    pub reserved: &'a AffinityMask,
    /// Optional represented CPU identifying the package, not necessarily eligible.
    pub package_anchor: Option<CpuId>,
    /// LLC grouping, defaulting to one LLC for cooperating groups.
    pub llc: LlcPolicy,
    /// Required or explicitly ignored hints.
    pub hints: MissingHintPolicy,
    /// Explicit strict device/node constraint.
    pub numa: NumaConstraint,
}
impl<'a> PlanRequest<'a> {
    /// Requests a cooperating group, known hints and one LLC, without reservations.
    pub fn new(workers: usize, candidates: &'a [CpuId], reserved: &'a AffinityMask) -> Self {
        Self {
            workers,
            candidates,
            reserved,
            package_anchor: None,
            llc: LlcPolicy::SameLlcRequired,
            hints: MissingHintPolicy::RequireKnown,
            numa: NumaConstraint::Any,
        }
    }
}
/// A concrete setup constraint could not be satisfied; no fallback or I/O occurred.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlanError {
    /// Candidate count exceeds this target's representable unique CPU set.
    TooManyCandidates,
    /// Worker count was zero.
    InvalidCount,
    /// Duplicate candidate ID.
    DuplicateCpu(CpuId),
    /// Supplied topology does not contain a required CPU.
    UnknownCpu(CpuId),
    /// Required advertised hint is absent.
    PriorityUnavailable(CpuId),
    /// Multiple eligible packages need explicit scope.
    AmbiguousPackage,
    /// Required data LLC is missing or ambiguous.
    LlcUnknown(CpuId),
    /// Strict device locality was unknown.
    DeviceLocalityUnknown,
    /// Too few distinct eligible cores under the requested constraints.
    InsufficientCores,
}
impl fmt::Display for PlanError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?}")
    }
}
impl Error for PlanError {}

/// Owned binding facts. Borrow the mask and use the existing affinity setter.
#[derive(Debug, Clone)]
pub struct WorkerBinding {
    cpu: CpuId,
    mask: AffinityMask,
    core: Box<[CpuId]>,
    hint: Option<PreferredCoreHint>,
    numa: Option<usize>,
    llc: Option<Arc<[CpuId]>>,
}
impl WorkerBinding {
    /// Selected logical CPU; logical ID tie-breaking is only reproducibility.
    pub fn cpu(&self) -> CpuId {
        self.cpu
    }
    /// Prepared singleton; applying it performs no mask rebuild.
    pub fn mask(&self) -> &AffinityMask {
        &self.mask
    }
    /// Complete protected physical core, including ineligible siblings.
    pub fn core_cpus(&self) -> &[CpuId] {
        &self.core
    }
    /// Selected ordinal provenance, or `None` in topology-only mode.
    pub fn hint(&self) -> Option<PreferredCoreHint> {
        self.hint
    }
    /// Reported NUMA node.
    pub fn numa_node_id(&self) -> Option<usize> {
        self.numa
    }
    /// Complete data LLC membership, when known.
    pub fn llc_cpus(&self) -> Option<&[CpuId]> {
        self.llc.as_deref()
    }
}

/// Frozen role-indexed placement. No syscall, restoration or mutation on Drop.
#[derive(Debug, Clone)]
pub struct PlacementPlan {
    bindings: Box<[WorkerBinding]>,
    reserved: AffinityMask,
    ranked: bool,
}
impl PlacementPlan {
    /// Worker bindings in role order, with O(1) slice indexing.
    pub fn bindings(&self) -> &[WorkerBinding] {
        &self.bindings
    }
    /// Whole-core reservations for every selected worker, not OS exclusivity.
    pub fn reserved_cores(&self) -> &AffinityMask {
        &self.reserved
    }
    /// Whether this plan used advertised ordinal hints.
    pub fn is_ranked(&self) -> bool {
        self.ranked
    }
}

/// Selects cores using only the supplied snapshots and constraints.
///
/// For cooperating groups, fitting LLC groups are compared lexicographically
/// by their descending top-N ordinal values, then selected logical IDs. This
/// policy never averages capability scores or asserts a measured speed winner.
pub fn plan_workers(
    topology: &SystemTopology,
    priorities: &PreferredCoreSnapshot,
    request: &PlanRequest<'_>,
) -> Result<PlacementPlan, PlanError> {
    if request.workers == 0 {
        return Err(PlanError::InvalidCount);
    }
    if request.candidates.len() > CPU_SETSIZE {
        return Err(PlanError::TooManyCandidates);
    }
    let node = match request.numa {
        NumaConstraint::Any => None,
        NumaConstraint::Node(node) | NumaConstraint::Device(Some(node)) => Some(node),
        NumaConstraint::Device(None) => return Err(PlanError::DeviceLocalityUnknown),
    };
    let anchor = request
        .package_anchor
        .map(|cpu| topology.cpu(cpu).ok_or(PlanError::UnknownCpu(cpu)))
        .transpose()?;
    let mut seen = [false; CPU_SETSIZE];
    let mut candidates = Vec::with_capacity(request.candidates.len());
    let mut package = anchor.map(|cpu| cpu.package_cpus());
    for &cpu in request.candidates {
        if std::mem::replace(&mut seen[cpu.get()], true) {
            return Err(PlanError::DuplicateCpu(cpu));
        }
        let record = topology.cpu(cpu).ok_or(PlanError::UnknownCpu(cpu))?;
        if record
            .core_cpus()
            .iter()
            .any(|&member| request.reserved.contains(member))
        {
            continue;
        }
        if node.is_some_and(|node| record.numa_node_id() != Some(node)) {
            continue;
        }
        if let Some(anchor) = anchor {
            if record.package_cpus() != anchor.package_cpus() {
                continue;
            }
        }
        if package.is_some_and(|package| package != record.package_cpus()) {
            return Err(PlanError::AmbiguousPackage);
        }
        package = Some(record.package_cpus());
        let hint = if request.hints == MissingHintPolicy::RequireKnown {
            let value = priorities
                .priority(cpu)
                .and_then(|row| row.selected)
                .ok_or(PlanError::PriorityUnavailable(cpu))?;
            // The immutable snapshot factory has one policy/compatible scale.
            // Raw capacity and signed scheduler values cannot enter this type.
            Some(value)
        } else {
            None
        };
        let llc = topology.data_llc(cpu);
        if request.workers > 1 && request.llc == LlcPolicy::SameLlcRequired && llc.is_none() {
            return Err(PlanError::LlcUnknown(cpu));
        }
        candidates.push((record, hint, llc));
    }
    candidates.sort_unstable_by(|a, b| {
        b.1.map(|v| v.value)
            .cmp(&a.1.map(|v| v.value))
            .then_with(|| a.0.cpu_id().cmp(&b.0.cpu_id()))
    });
    let mut cores = [false; CPU_SETSIZE];
    candidates.retain(|(cpu, _, _)| !std::mem::replace(&mut cores[cpu.core_cpus()[0].get()], true));
    if candidates.len() < request.workers {
        return Err(PlanError::InsufficientCores);
    }
    let mut best = Vec::with_capacity(request.workers);
    if request.workers == 1 || request.llc == LlcPolicy::AnyLlc {
        best.extend(0..request.workers);
    } else {
        let mut tried = Vec::with_capacity(topology.caches().len());
        let mut trial = Vec::with_capacity(request.workers);
        for (_, _, group) in &candidates {
            let group = group.unwrap();
            let key = group as *const _;
            if tried.contains(&key) {
                continue;
            }
            tried.push(key);
            trial.clear();
            trial.extend(
                candidates
                    .iter()
                    .enumerate()
                    .filter(|(_, candidate)| {
                        candidate.2.is_some_and(|cache| std::ptr::eq(cache, group))
                    })
                    .take(request.workers)
                    .map(|(index, _)| index),
            );
            if trial.len() < request.workers {
                continue;
            }
            let order = trial
                .iter()
                .map(|&index| candidates[index].1.map(|v| v.value))
                .cmp(
                    best.iter()
                        .map(|&index| candidates[index].1.map(|v| v.value)),
                );
            let ids_better = trial
                .iter()
                .map(|&index| candidates[index].0.cpu_id())
                .cmp(best.iter().map(|&index| candidates[index].0.cpu_id()))
                .is_lt();
            if best.is_empty() || order.is_gt() || (order.is_eq() && ids_better) {
                best.clear();
                best.extend_from_slice(&trial);
            }
        }
        if best.is_empty() {
            return Err(PlanError::InsufficientCores);
        }
    }
    let mut reserved = AffinityMask::new();
    let mut shared_llcs: Vec<(*const crate::CacheTopology, Arc<[CpuId]>)> = Vec::new();
    let bindings = best
        .into_iter()
        .map(|index| {
            let (record, hint, llc) = candidates[index];
            for &member in record.core_cpus() {
                reserved.insert(member);
            }
            let mut mask = AffinityMask::new();
            mask.insert(record.cpu_id());
            WorkerBinding {
                cpu: record.cpu_id(),
                mask,
                core: record.core_cpus().into(),
                hint,
                numa: record.numa_node_id(),
                llc: llc.map(|cache| {
                    let key = cache as *const _;
                    if let Some((_, members)) = shared_llcs.iter().find(|(other, _)| *other == key)
                    {
                        return Arc::clone(members);
                    }
                    let members: Arc<[CpuId]> = cache.shared_cpus().into();
                    shared_llcs.push((key, Arc::clone(&members)));
                    members
                }),
            }
        })
        .collect();
    Ok(PlacementPlan {
        bindings,
        reserved,
        ranked: request.hints == MissingHintPolicy::RequireKnown,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::performance::{PreferredCoreOptions, PriorityPolicy};
    use std::{collections::BTreeMap, fs};
    // CPU, full core, full package, full LLC (or unknown), node, optional rank.
    type Entry<'a> = (usize, &'a str, &'a str, Option<&'a str>, usize, Option<u32>);
    fn fixture(entries: &[Entry<'_>]) -> (SystemTopology, PreferredCoreSnapshot) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let mut nodes: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
        for &(id, core, package, llc, node, rank) in entries {
            let path = root.join(format!("cpu/cpu{id}"));
            fs::create_dir_all(path.join("topology")).unwrap();
            fs::create_dir_all(path.join("cache")).unwrap();
            fs::write(path.join("topology/core_cpus_list"), core).unwrap();
            fs::write(path.join("topology/package_cpus_list"), package).unwrap();
            if let Some(llc) = llc {
                fs::create_dir_all(path.join("cache/index0")).unwrap();
                for (name, value) in [
                    ("level", "3"),
                    ("type", "Unified"),
                    ("shared_cpu_list", llc),
                ] {
                    fs::write(path.join("cache/index0").join(name), value).unwrap();
                }
            }
            if let Some(rank) = rank {
                fs::create_dir_all(path.join("cpufreq")).unwrap();
                fs::write(
                    path.join("cpufreq/amd_pstate_prefcore_ranking"),
                    rank.to_string(),
                )
                .unwrap();
            }
            nodes.entry(node).or_default().push(id);
        }
        let ids = entries
            .iter()
            .map(|entry| CpuId::new(entry.0).unwrap())
            .collect::<Vec<_>>();
        fs::create_dir_all(root.join("node")).unwrap();
        fs::write(
            root.join("node/online"),
            nodes
                .keys()
                .map(usize::to_string)
                .collect::<Vec<_>>()
                .join(","),
        )
        .unwrap();
        for (&node, members) in &nodes {
            let path = root.join(format!("node/node{node}"));
            fs::create_dir_all(&path).unwrap();
            fs::write(
                path.join("cpulist"),
                members
                    .iter()
                    .map(usize::to_string)
                    .collect::<Vec<_>>()
                    .join(","),
            )
            .unwrap();
            fs::write(
                path.join("distance"),
                nodes
                    .keys()
                    .map(|&other| if node == other { "10" } else { "20" })
                    .collect::<Vec<_>>()
                    .join(" "),
            )
            .unwrap();
        }
        let topology =
            crate::topology::fixture_at(&root.join("cpu"), &root.join("node"), &ids).unwrap();
        let hints = crate::performance::preferred_at(
            &root.join("cpu"),
            root,
            root,
            &ids,
            &PreferredCoreOptions::new(PriorityPolicy::AmdCachedOnly),
        )
        .unwrap();
        (topology, hints)
    }
    fn cpu(id: usize) -> CpuId {
        CpuId::new(id).unwrap()
    }
    #[test]
    fn cooperating_groups_use_ordinal_vectors_and_full_sibling_reservations() {
        let (topology, hints) = fixture(&[
            (6, "2,6", "0-7", Some("0,2,4,6"), 0, Some(230)),
            (4, "0,4", "0-7", Some("0,2,4,6"), 0, Some(240)),
            (3, "3,7", "0-7", Some("1,3,5,7"), 0, Some(235)),
            (1, "1,5", "0-7", Some("1,3,5,7"), 0, Some(235)),
        ]);
        let candidates = [cpu(6), cpu(4), cpu(3), cpu(1)];
        let empty = AffinityMask::new();
        let plan =
            plan_workers(&topology, &hints, &PlanRequest::new(2, &candidates, &empty)).unwrap();
        assert_eq!(
            plan.bindings()
                .iter()
                .map(WorkerBinding::cpu)
                .collect::<Vec<_>>(),
            [cpu(4), cpu(6)]
        );
        assert_eq!(
            plan.reserved_cores().iter().collect::<Vec<_>>(),
            [cpu(0), cpu(2), cpu(4), cpu(6)]
        );
        assert!(std::ptr::eq(
            plan.bindings()[0].llc_cpus().unwrap().as_ptr(),
            plan.bindings()[1].llc_cpus().unwrap().as_ptr()
        ));
        let mut reserved = AffinityMask::new();
        reserved.insert(cpu(0));
        let mut request = PlanRequest::new(2, &candidates, &reserved);
        let plan = plan_workers(&topology, &hints, &request).unwrap();
        assert_eq!(
            plan.bindings()
                .iter()
                .map(WorkerBinding::cpu)
                .collect::<Vec<_>>(),
            [cpu(1), cpu(3)]
        );
        request.workers = 4;
        assert_eq!(
            plan_workers(&topology, &hints, &request).unwrap_err(),
            PlanError::InsufficientCores
        );
    }
    #[test]
    fn package_scope_missing_hints_unknown_llc_and_strict_numa_are_explicit() {
        let (topology, hints) = fixture(&[
            (2, "2,6", "2,6", None, 0, Some(220)),
            (9, "9,13", "9,13", None, 2, Some(240)),
        ]);
        let ids = [cpu(2), cpu(9)];
        let empty = AffinityMask::new();
        let mut request = PlanRequest::new(1, &ids, &empty);
        assert_eq!(
            plan_workers(&topology, &hints, &request).unwrap_err(),
            PlanError::AmbiguousPackage
        );
        request.package_anchor = Some(cpu(9));
        assert_eq!(
            plan_workers(&topology, &hints, &request)
                .unwrap()
                .bindings()[0]
                .cpu(),
            cpu(9)
        );
        request.numa = NumaConstraint::Device(None);
        assert_eq!(
            plan_workers(&topology, &hints, &request).unwrap_err(),
            PlanError::DeviceLocalityUnknown
        );
        let (topology, hints) = fixture(&[
            (2, "2,6", "2,3,6,7", None, 0, Some(220)),
            (3, "3,7", "2,3,6,7", None, 0, None),
        ]);
        let ids = [cpu(2), cpu(3)];
        let mut request = PlanRequest::new(1, &ids, &empty);
        assert_eq!(
            plan_workers(&topology, &hints, &request).unwrap_err(),
            PlanError::PriorityUnavailable(cpu(3))
        );
        request.hints = MissingHintPolicy::TopologyOnly;
        assert!(
            !plan_workers(&topology, &hints, &request)
                .unwrap()
                .is_ranked()
        );
        request.workers = 2;
        assert_eq!(
            plan_workers(&topology, &hints, &request).unwrap_err(),
            PlanError::LlcUnknown(cpu(2))
        );
        request.llc = LlcPolicy::AnyLlc;
        assert_eq!(
            plan_workers(&topology, &hints, &request)
                .unwrap()
                .bindings()
                .len(),
            2
        );
    }
    #[test]
    fn smt_siblings_are_not_two_physical_cores() {
        let (topology, hints) = fixture(&[
            (0, "0,4", "0,4", None, 0, Some(200)),
            (4, "0,4", "0,4", None, 0, Some(240)),
        ]);
        let ids = [cpu(0), cpu(4)];
        let empty = AffinityMask::new();
        let mut request = PlanRequest::new(2, &ids, &empty);
        request.llc = LlcPolicy::AnyLlc;
        assert_eq!(
            plan_workers(&topology, &hints, &request).unwrap_err(),
            PlanError::InsufficientCores
        );
        request.workers = 1;
        assert_eq!(
            plan_workers(&topology, &hints, &request)
                .unwrap()
                .bindings()[0]
                .cpu(),
            cpu(4)
        );
    }
}
