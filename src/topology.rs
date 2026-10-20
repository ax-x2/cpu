//! Immutable topology

use crate::{CpuId, affinity::CPU_SETSIZE};
use std::{
    collections::{HashMap, hash_map::Entry},
    fs::{self, File},
    io::{self, Read},
    num::NonZeroUsize,
    path::{Path, PathBuf},
    sync::Arc,
};

const CPU_SYSFS_PATH: &str = "/sys/devices/system/cpu";
const NODE_SYSFS_PATH: &str = "/sys/devices/system/node";
const MASK_WORDS: usize = CPU_SETSIZE.div_ceil(64);
type Members = Arc<[CpuId]>;
type MemberPool = HashMap<MembershipMask, Members>;

/// Kernel cache type from sysfs `cache/indexN/type`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CacheType {
    /// A cache for data.
    Data,
    /// A cache for instructions.
    Instruction,
    /// A cache for both data and instructions.
    Unified,
}

impl CacheType {
    /// Whether this cache can contain data.
    #[inline]
    pub const fn supports_data(self) -> bool {
        matches!(self, Self::Data | Self::Unified)
    }

    /// Whether this cache can contain instructions.
    #[inline]
    pub const fn supports_instructions(self) -> bool {
        matches!(self, Self::Instruction | Self::Unified)
    }
}

/// One distinct kernel-reported cache instance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CacheTopology {
    level: usize,
    cache_type: CacheType,
    id: Option<usize>,
    shared_cpus: Members,
    size_bytes: Option<u64>,
}

impl CacheTopology {
    /// Kernel cache level (L1, L2, ...).
    #[inline]
    pub fn level(&self) -> usize {
        self.level
    }

    /// Kernel cache type.
    #[inline]
    pub fn cache_type(&self) -> CacheType {
        self.cache_type
    }

    /// Kernel cache-instance ID, when exposed.
    #[inline]
    pub fn id(&self) -> Option<usize> {
        self.id
    }

    /// Complete kernel membership, including CPUs outside the discovery selection.
    #[inline]
    pub fn shared_cpus(&self) -> &[CpuId] {
        &self.shared_cpus
    }

    /// Cache capacity in bytes, when exposed.
    #[inline]
    pub fn size_bytes(&self) -> Option<u64> {
        self.size_bytes
    }
}

/// Kernel-reported topology domains for one selected logical CPU.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CpuTopology {
    cpu_id: CpuId,
    core_cpus: Members,
    package_cpus: Members,
    die_cpus: Option<Members>,
    numa_node_id: Option<usize>,
    cache_indices: Box<[usize]>,
    data_llc_index: Option<usize>,
}

impl CpuTopology {
    /// Logical CPU described by this record.
    #[inline]
    pub fn cpu_id(&self) -> CpuId {
        self.cpu_id
    }

    /// Hardware threads in this physical core, without filtering to the selection.
    #[inline]
    pub fn core_cpus(&self) -> &[CpuId] {
        &self.core_cpus
    }

    /// Complete kernel membership of the physical package.
    #[inline]
    pub fn package_cpus(&self) -> &[CpuId] {
        &self.package_cpus
    }

    /// Complete die membership, when Linux exposes a die domain.
    #[inline]
    pub fn die_cpus(&self) -> Option<&[CpuId]> {
        self.die_cpus.as_deref()
    }

    /// NUMA node containing this CPU, when exposed.
    #[inline]
    pub fn numa_node_id(&self) -> Option<usize> {
        self.numa_node_id
    }
}

/// NUMA membership and relative distances to every online node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NumaNode {
    id: usize,
    cpus: Members,
    distances: Box<[(usize, u32)]>,
}

impl NumaNode {
    /// Kernel node ID, which need not be dense or bounded by CPU mask capacity.
    #[inline]
    pub fn id(&self) -> usize {
        self.id
    }

    /// Complete kernel CPU membership; memory-only nodes have an empty list.
    #[inline]
    pub fn cpus(&self) -> &[CpuId] {
        &self.cpus
    }

    /// `(node_id, relative_distance)` pairs in ascending node-ID order.
    #[inline]
    pub fn distances(&self) -> impl ExactSizeIterator<Item = (usize, u32)> + '_ {
        self.distances.iter().copied()
    }

    /// Relative distance to an online node, using a sparse-ID binary search.
    #[inline]
    pub fn distance_to(&self, node_id: usize) -> Option<u32> {
        self.distances
            .binary_search_by_key(&node_id, |&(id, _)| id)
            .ok()
            .map(|index| self.distances[index].1)
    }
}

/// Immutable startup snapshot of selected CPUs, their caches, and all online NUMA nodes.
///
/// Queries borrow storage without allocation, I/O, locks, or reference-count
/// operations. Cloning the whole snapshot allocates and is a setup operation.
/// The snapshot is not automatically refreshed when topology changes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SystemTopology {
    cpus: Box<[CpuTopology]>,
    caches: Box<[CacheTopology]>,
    numa_nodes: Box<[NumaNode]>,
    cpu_index: Box<[Option<NonZeroUsize>]>,
    physical_core_count: usize,
}

impl SystemTopology {
    /// Selected CPUs in the order supplied to [`discover_topology`].
    #[inline]
    pub fn cpus(&self) -> &[CpuTopology] {
        &self.cpus
    }

    /// Every distinct cache referenced by a selected CPU.
    #[inline]
    pub fn caches(&self) -> &[CacheTopology] {
        &self.caches
    }

    /// All online NUMA nodes, including nodes without CPUs.
    #[inline]
    pub fn numa_nodes(&self) -> &[NumaNode] {
        &self.numa_nodes
    }

    /// Looks up a selected CPU in constant time.
    #[inline]
    pub fn cpu(&self, cpu: CpuId) -> Option<&CpuTopology> {
        let index = self.cpu_index.get(cpu.0)?.as_ref()?.get() - 1;
        Some(&self.cpus[index])
    }

    /// Looks up an online NUMA node by its sparse kernel ID.
    #[inline]
    pub fn numa_node(&self, node_id: usize) -> Option<&NumaNode> {
        self.numa_nodes
            .binary_search_by_key(&node_id, NumaNode::id)
            .ok()
            .map(|index| &self.numa_nodes[index])
    }

    /// Cache hierarchy in numeric sysfs `indexN` order, without allocation.
    #[inline]
    pub fn caches_for(&self, cpu: CpuId) -> Option<impl ExactSizeIterator<Item = &CacheTopology>> {
        Some(
            self.cpu(cpu)?
                .cache_indices
                .iter()
                .map(|&index| &self.caches[index]),
        )
    }

    /// Unique highest-level data-capable cache, precomputed during discovery.
    ///
    /// Returns `None` for an unselected CPU, no data-capable cache, or multiple
    /// distinct caches at the highest data-cache level.
    #[inline]
    pub fn data_llc(&self, cpu: CpuId) -> Option<&CacheTopology> {
        Some(&self.caches[self.cpu(cpu)?.data_llc_index?])
    }

    /// Number of physical cores represented by the selected CPUs.
    ///
    /// Selecting only one SMT sibling still counts its core. For a machine-wide
    /// count, discover the CPUs returned by [`online_cpus`].
    #[inline]
    pub fn physical_core_count(&self) -> usize {
        self.physical_core_count
    }
}

/// Discovers all CPU, cache, and NUMA fields for the selected CPUs.
///
/// This performs blocking sysfs I/O and heap allocation. Call it during setup on
/// a stable topology. Required `core_cpus_list` and `package_cpus_list` attributes
/// are read directly without legacy aliases or numeric-ID fallbacks. Required
/// read/parse errors propagate; missing optional die/cache/NUMA fields remain
/// absent. Duplicate input IDs return `EINVAL`. Empty selection is valid and
/// still discovers online NUMA nodes. Kernel lists retain their complete scope.
///
/// ```no_run
/// # fn main() -> std::io::Result<()> {
/// let allowed = cpu::cpu_affinity(0)?;
/// let topology = cpu::discover_topology(&allowed)?;
/// for cpu in topology.cpus() {
///     println!("CPU {}: core {:?}", cpu.cpu_id().get(), cpu.core_cpus());
/// }
/// # Ok(())
/// # }
/// ```
pub fn discover_topology(cpus: &[CpuId]) -> io::Result<SystemTopology> {
    discover_topology_at(
        Path::new(CPU_SYSFS_PATH),
        Path::new(NODE_SYSFS_PATH),
        cpus,
        &mut SysfsReader::default(),
    )
}

/// Reads all globally online logical CPUs, in canonical kernel order.
///
/// This startup operation reads sysfs and allocates. It does not report the
/// calling thread's cpuset restrictions; use [`crate::cpu_affinity`] for that.
pub fn online_cpus() -> io::Result<Vec<CpuId>> {
    SysfsReader::default().read(Path::new(CPU_SYSFS_PATH).join("online"), |text| {
        Ok(parse_membership(text)?.iter().collect())
    })
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct MembershipMask([u64; MASK_WORDS]);

impl MembershipMask {
    fn iter(&self) -> impl Iterator<Item = CpuId> + '_ {
        self.0.iter().enumerate().flat_map(|(word_index, &word)| {
            let mut bits = word;
            std::iter::from_fn(move || {
                if bits == 0 {
                    return None;
                }
                let bit = bits.trailing_zeros() as usize;
                bits &= bits - 1;
                Some(CpuId(word_index * 64 + bit))
            })
        })
    }
}

fn intern_members(pool: &mut MemberPool, mask: MembershipMask) -> Members {
    pool.entry(mask)
        .or_insert_with(|| mask.iter().collect())
        .clone()
}

#[derive(Default)]
struct SysfsReader {
    scratch: String,
    #[cfg(test)]
    reads: HashMap<PathBuf, usize>,
}

impl SysfsReader {
    fn read<T>(
        &mut self,
        path: impl AsRef<Path>,
        parse: impl FnOnce(&str) -> io::Result<T>,
    ) -> io::Result<T> {
        let path = path.as_ref();
        #[cfg(test)]
        {
            *self.reads.entry(path.to_owned()).or_default() += 1;
        }
        self.scratch.clear();
        File::open(path)?.read_to_string(&mut self.scratch)?;
        parse(self.scratch.trim())
    }

    fn field<T>(
        &mut self,
        directory: &mut PathBuf,
        name: &str,
        parse: impl FnOnce(&str) -> io::Result<T>,
    ) -> io::Result<T> {
        directory.push(name);
        let result = self.read(&*directory, parse);
        directory.pop();
        result
    }
}

fn optional<T>(result: io::Result<T>) -> io::Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

#[cfg(test)]
pub(crate) fn fixture_at(
    cpu_root: &Path,
    node_root: &Path,
    cpus: &[CpuId],
) -> io::Result<SystemTopology> {
    discover_topology_at(cpu_root, node_root, cpus, &mut SysfsReader::default())
}

fn discover_topology_at(
    root: &Path,
    node_root: &Path,
    cpus: &[CpuId],
    reader: &mut SysfsReader,
) -> io::Result<SystemTopology> {
    let index_len = cpus.iter().map(|cpu| cpu.0 + 1).max().unwrap_or(0);
    let mut cpu_index = vec![None; index_len];
    for (index, cpu) in cpus.iter().enumerate() {
        let slot = &mut cpu_index[cpu.0];
        if slot.is_some() {
            return Err(io::Error::from_raw_os_error(libc::EINVAL));
        }
        *slot = NonZeroUsize::new(index + 1);
    }
    let mut pool = MemberPool::new();
    let numa_nodes = read_numa_nodes(reader, &mut pool, node_root)?;
    let mut node_of_cpu = vec![None; index_len];
    for node in &numa_nodes {
        for cpu in node.cpus.iter() {
            if let Some(slot) = node_of_cpu.get_mut(cpu.0) {
                *slot = Some(node.id);
            }
        }
    }
    let mut core_domains = vec![None; cpus.len()];
    let mut package_domains = vec![None; cpus.len()];
    let mut die_domains = vec![None; cpus.len()];
    let mut caches = Vec::new();
    let mut cache_keys = HashMap::new();
    let mut cache_entries = Vec::new();
    let mut topology_cpus = Vec::with_capacity(cpus.len());
    let mut physical_core_count = 0;

    for (slot, &cpu_id) in cpus.iter().enumerate() {
        let cpu_dir = root.join(format!("cpu{}", cpu_id.0));
        let mut topology_dir = cpu_dir.join("topology");
        let new_core = core_domains[slot].is_none();
        let core_cpus = read_domain(
            reader,
            &mut pool,
            &mut topology_dir,
            "core_cpus_list",
            slot,
            &cpu_index,
            &mut core_domains,
        )?;
        physical_core_count += usize::from(new_core);
        let package_cpus = read_domain(
            reader,
            &mut pool,
            &mut topology_dir,
            "package_cpus_list",
            slot,
            &cpu_index,
            &mut package_domains,
        )?;
        let die_cpus = optional(read_domain(
            reader,
            &mut pool,
            &mut topology_dir,
            "die_cpus_list",
            slot,
            &cpu_index,
            &mut die_domains,
        ))?;

        cache_entries.clear();
        for entry in fs::read_dir(cpu_dir.join("cache"))? {
            let path = entry?.path();
            if let Some(index) = path
                .file_name()
                .and_then(|name| name.to_str())
                .and_then(|name| name.strip_prefix("index"))
            {
                cache_entries.push((parse_usize(index)?, path));
            }
        }
        cache_entries.sort_unstable_by_key(|(index, _)| *index);
        let mut cache_indices = Vec::with_capacity(cache_entries.len());
        for (_, path) in &mut cache_entries {
            cache_indices.push(read_cache(
                reader,
                &mut pool,
                path,
                &mut caches,
                &mut cache_keys,
            )?);
        }
        let data_llc_index = find_data_llc(&caches, &cache_indices);
        topology_cpus.push(CpuTopology {
            cpu_id,
            core_cpus,
            package_cpus,
            die_cpus,
            numa_node_id: node_of_cpu[cpu_id.0],
            cache_indices: cache_indices.into_boxed_slice(),
            data_llc_index,
        });
    }
    Ok(SystemTopology {
        cpus: topology_cpus.into_boxed_slice(),
        caches: caches.into_boxed_slice(),
        numa_nodes: numa_nodes.into_boxed_slice(),
        cpu_index: cpu_index.into_boxed_slice(),
        physical_core_count,
    })
}

fn read_domain(
    reader: &mut SysfsReader,
    pool: &mut MemberPool,
    directory: &mut PathBuf,
    field: &str,
    slot: usize,
    cpu_index: &[Option<NonZeroUsize>],
    domains: &mut [Option<Members>],
) -> io::Result<Members> {
    if let Some(members) = &domains[slot] {
        return Ok(members.clone());
    }
    let mask = reader.field(directory, field, parse_membership)?;
    let members = intern_members(pool, mask);
    domains[slot] = Some(members.clone());
    for cpu in members.iter() {
        if let Some(Some(index)) = cpu_index.get(cpu.0) {
            domains[index.get() - 1] = Some(members.clone());
        }
    }
    Ok(members)
}

fn read_numa_nodes(
    reader: &mut SysfsReader,
    pool: &mut MemberPool,
    root: &Path,
) -> io::Result<Vec<NumaNode>> {
    let Some(node_ids) = optional(reader.read(root.join("online"), parse_node_ids))? else {
        return Ok(Vec::new());
    };
    let mut nodes = Vec::with_capacity(node_ids.len());
    for &id in &node_ids {
        let mut directory = root.join(format!("node{id}"));
        let distances = reader.field(&mut directory, "distance", |text| {
            let values = text
                .split_whitespace()
                .map(|value| {
                    value
                        .parse::<u32>()
                        .map_err(|_| invalid_data("invalid NUMA distance"))
                })
                .collect::<io::Result<Vec<_>>>()?;
            if values.len() != node_ids.len() {
                return Err(invalid_data("NUMA distance row length mismatch"));
            }
            Ok(node_ids.iter().copied().zip(values).collect::<Box<[_]>>())
        })?;
        let mask = reader.field(&mut directory, "cpulist", parse_membership)?;
        nodes.push(NumaNode {
            id,
            cpus: intern_members(pool, mask),
            distances,
        });
    }
    Ok(nodes)
}

#[derive(PartialEq, Eq, Hash)]
enum CacheKey {
    Id(usize, CacheType, usize),
    Sharing(usize, CacheType, MembershipMask),
}

fn read_cache(
    reader: &mut SysfsReader,
    pool: &mut MemberPool,
    directory: &mut PathBuf,
    caches: &mut Vec<CacheTopology>,
    keys: &mut HashMap<CacheKey, usize>,
) -> io::Result<usize> {
    let level = reader.field(directory, "level", parse_usize)?;
    let cache_type = reader.field(directory, "type", |text| match text {
        "Data" => Ok(CacheType::Data),
        "Instruction" => Ok(CacheType::Instruction),
        "Unified" => Ok(CacheType::Unified),
        _ => Err(invalid_data("invalid cache type")),
    })?;
    let id = optional(reader.field(directory, "id", parse_usize))?;
    let mut sharing = None;
    let key = match id {
        Some(id) => CacheKey::Id(level, cache_type, id),
        None => {
            let mask = reader.field(directory, "shared_cpu_list", parse_membership)?;
            sharing = Some(mask);
            CacheKey::Sharing(level, cache_type, mask)
        }
    };
    match keys.entry(key) {
        Entry::Occupied(entry) => Ok(*entry.get()),
        Entry::Vacant(entry) => {
            let sharing = match sharing {
                Some(mask) => mask,
                None => reader.field(directory, "shared_cpu_list", parse_membership)?,
            };
            let size_bytes = optional(reader.field(directory, "size", parse_cache_size))?;
            let index = caches.len();
            caches.push(CacheTopology {
                level,
                cache_type,
                id,
                shared_cpus: intern_members(pool, sharing),
                size_bytes,
            });
            entry.insert(index);
            Ok(index)
        }
    }
}

fn find_data_llc(caches: &[CacheTopology], indices: &[usize]) -> Option<usize> {
    let mut result = None;
    let mut highest_level = 0;
    let mut ambiguous = false;
    for &index in indices {
        let cache = &caches[index];
        if !cache.cache_type.supports_data() {
            continue;
        }
        if cache.level > highest_level || result.is_none() {
            highest_level = cache.level;
            result = Some(index);
            ambiguous = false;
        } else if cache.level == highest_level && result != Some(index) {
            ambiguous = true;
        }
    }
    if ambiguous { None } else { result }
}

fn invalid_data(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn parse_usize(text: &str) -> io::Result<usize> {
    text.parse()
        .map_err(|_| invalid_data("invalid sysfs integer"))
}

fn parse_range(text: &str) -> io::Result<(usize, usize)> {
    match text.split_once('-') {
        Some((start, end)) => {
            let start = parse_usize(start)?;
            let end = parse_usize(end)?;
            if start > end {
                return Err(invalid_data("reversed sysfs range"));
            }
            Ok((start, end))
        }
        None => {
            let id = parse_usize(text)?;
            Ok((id, id))
        }
    }
}

fn parse_membership(text: &str) -> io::Result<MembershipMask> {
    let mut mask = MembershipMask([0; MASK_WORDS]);
    if !text.is_empty() {
        for part in text.split(',') {
            let (start, end) = parse_range(part)?;
            if end >= CPU_SETSIZE {
                return Err(invalid_data("CPU exceeds fixed mask capacity"));
            }
            for cpu in start..=end {
                mask.0[cpu / 64] |= 1u64 << (cpu % 64);
            }
        }
    }
    Ok(mask)
}

fn parse_node_ids(text: &str) -> io::Result<Vec<usize>> {
    let mut ids = Vec::new();
    if !text.is_empty() {
        for part in text.split(',') {
            let (start, end) = parse_range(part)?;
            ids.extend(start..=end);
        }
    }
    Ok(ids)
}

fn parse_cache_size(text: &str) -> io::Result<u64> {
    let (digits, scale) = if let Some(digits) = text.strip_suffix('K') {
        (digits, 1024u64)
    } else if let Some(digits) = text.strip_suffix('M') {
        (digits, 1024 * 1024)
    } else {
        (text, 1)
    };
    digits
        .parse::<u64>()
        .map_err(|_| invalid_data("invalid cache size"))?
        .checked_mul(scale)
        .ok_or_else(|| invalid_data("cache size overflow"))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixture {
        _temp: tempfile::TempDir,
        root: PathBuf,
        nodes: PathBuf,
    }

    impl Fixture {
        fn new() -> Self {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path().join("cpu");
            let nodes = temp.path().join("node");
            fs::create_dir_all(&root).unwrap();
            fs::create_dir_all(&nodes).unwrap();
            Self {
                _temp: temp,
                root,
                nodes,
            }
        }

        fn cpu(&self, id: usize, core: &str, package: &str, die: Option<&str>) {
            let directory = self.root.join(format!("cpu{id}"));
            fs::create_dir_all(directory.join("topology")).unwrap();
            fs::create_dir_all(directory.join("cache")).unwrap();
            fs::write(directory.join("topology/core_cpus_list"), core).unwrap();
            fs::write(directory.join("topology/package_cpus_list"), package).unwrap();
            if let Some(die) = die {
                fs::write(directory.join("topology/die_cpus_list"), die).unwrap();
            }
        }

        fn cache(
            &self,
            cpu: usize,
            index: usize,
            kind: (usize, &str),
            id: Option<usize>,
            sharing: &str,
        ) -> PathBuf {
            let directory = self.root.join(format!("cpu{cpu}/cache/index{index}"));
            fs::create_dir_all(&directory).unwrap();
            fs::write(directory.join("level"), kind.0.to_string()).unwrap();
            fs::write(directory.join("type"), kind.1).unwrap();
            fs::write(directory.join("shared_cpu_list"), sharing).unwrap();
            fs::write(directory.join("size"), "32K").unwrap();
            if let Some(id) = id {
                fs::write(directory.join("id"), id.to_string()).unwrap();
            }
            directory
        }

        fn node(&self, id: usize, cpus: &str, distances: &str) {
            let directory = self.nodes.join(format!("node{id}"));
            fs::create_dir_all(&directory).unwrap();
            fs::write(directory.join("cpulist"), cpus).unwrap();
            fs::write(directory.join("distance"), distances).unwrap();
        }

        fn discover(&self, selected: &[usize]) -> io::Result<SystemTopology> {
            let cpus = selected
                .iter()
                .map(|&id| CpuId::new(id).unwrap())
                .collect::<Vec<_>>();
            discover_topology_at(&self.root, &self.nodes, &cpus, &mut SysfsReader::default())
        }
    }

    fn ids(ids: &[usize]) -> Vec<CpuId> {
        ids.iter().map(|&id| CpuId::new(id).unwrap()).collect()
    }

    #[test]
    fn full_snapshot_preserves_order_and_interns_cache_and_domain_storage() {
        let fixture = Fixture::new();
        for cpu in 0..2 {
            fixture.cpu(cpu, &cpu.to_string(), "0-1", Some("0-1"));
            fixture.cache(cpu, 10, (3, "Unified"), Some(0), "0-1");
            fixture.cache(cpu, 2, (2, "Unified"), Some(cpu), &cpu.to_string());
            fixture.cache(cpu, 1, (1, "Instruction"), Some(cpu), &cpu.to_string());
            fixture.cache(cpu, 0, (1, "Data"), Some(cpu), &cpu.to_string());
        }
        let selected = ids(&[1, 0]);
        let mut reader = SysfsReader::default();
        let topology =
            discover_topology_at(&fixture.root, &fixture.nodes, &selected, &mut reader).unwrap();
        assert!(topology.cpus().iter().map(CpuTopology::cpu_id).eq(selected));
        assert_eq!(topology.physical_core_count(), 2);
        assert_eq!(topology.caches().len(), 7);
        assert!(Arc::ptr_eq(
            &topology.cpus[0].package_cpus,
            &topology.cpus[1].package_cpus
        ));
        assert!(Arc::ptr_eq(
            &topology.cpus[0].package_cpus,
            topology.cpus[0].die_cpus.as_ref().unwrap()
        ));
        assert_eq!(topology.cpu(CpuId(1)).unwrap().core_cpus(), ids(&[1]));
        assert_eq!(
            topology.cpu(CpuId(0)).unwrap().die_cpus(),
            Some(ids(&[0, 1]).as_slice())
        );
        assert_eq!(
            topology
                .caches_for(CpuId(0))
                .unwrap()
                .map(CacheTopology::level)
                .collect::<Vec<_>>(),
            [1, 1, 2, 3]
        );
        assert_eq!(
            topology
                .caches_for(CpuId(0))
                .unwrap()
                .nth(1)
                .unwrap()
                .cache_type(),
            CacheType::Instruction
        );
        let llc = topology.data_llc(CpuId(0)).unwrap();
        assert!(std::ptr::eq(llc, topology.data_llc(CpuId(1)).unwrap()));
        assert!(Arc::ptr_eq(
            &llc.shared_cpus,
            &topology.cpus[0].package_cpus
        ));
        assert_eq!(
            (llc.id(), llc.level(), llc.size_bytes()),
            (Some(0), 3, Some(32768))
        );
        assert_eq!(llc.shared_cpus(), ids(&[0, 1]));
        assert!(
            !reader
                .reads
                .contains_key(&fixture.root.join("cpu0/topology/package_cpus_list"))
        );
        assert!(
            !reader
                .reads
                .contains_key(&fixture.root.join("cpu0/topology/die_cpus_list"))
        );
        assert!(
            !reader
                .reads
                .contains_key(&fixture.root.join("cpu0/cache/index10/size"))
        );
        assert!(
            !reader
                .reads
                .contains_key(&fixture.root.join("cpu0/cache/index10/shared_cpu_list"))
        );
        assert!(reader.reads.values().all(|&count| count == 1));
        assert_eq!(topology.cpu(CpuId(3)), None);
        assert!(topology.caches_for(CpuId(3)).is_none());
        assert!(topology.data_llc(CpuId(3)).is_none());
    }

    #[test]
    fn subset_core_count_includes_non_first_smt_siblings_across_packages() {
        let fixture = Fixture::new();
        fixture.cpu(1, "0-1", "0-3", None);
        fixture.cpu(9, "8-9", "8-11", None);
        // Numeric core/package files are deliberately irrelevant, even defaults -1.
        for cpu in [1, 9] {
            fs::write(fixture.root.join(format!("cpu{cpu}/topology/core_id")), "0").unwrap();
            fs::write(
                fixture
                    .root
                    .join(format!("cpu{cpu}/topology/physical_package_id")),
                "-1",
            )
            .unwrap();
        }
        let topology = fixture.discover(&[9, 1]).unwrap();
        assert_eq!(topology.physical_core_count(), 2);
        assert_eq!(topology.cpus()[0].core_cpus(), ids(&[8, 9]));
        assert_eq!(topology.cpus()[0].package_cpus(), ids(&[8, 9, 10, 11]));
        assert!(topology.cpus()[0].die_cpus().is_none());
        fixture.cpu(0, "0-1", "0-3", None);
        assert_eq!(fixture.discover(&[1, 0]).unwrap().physical_core_count(), 1);
    }

    #[test]
    fn sparse_numa_ids_and_memory_only_nodes_preserve_distances() {
        let fixture = Fixture::new();
        let large_node = CPU_SETSIZE + 17;
        fs::write(fixture.nodes.join("online"), format!("0,2,{large_node}\n")).unwrap();
        fixture.node(0, "0", "10 21 31");
        fixture.node(2, "1", "21 10 22");
        fixture.node(large_node, "", "31 22 10");
        fixture.cpu(0, "0", "0-1", None);
        fixture.cpu(1, "1", "0-1", None);
        let topology = fixture.discover(&[1]).unwrap();
        assert_eq!(topology.cpus()[0].numa_node_id(), Some(2));
        assert_eq!(topology.numa_nodes().len(), 3);
        assert_eq!(
            topology.numa_node(2).unwrap().distance_to(large_node),
            Some(22)
        );
        assert_eq!(topology.numa_node(0).unwrap().distance_to(1), None);
        assert_eq!(topology.numa_node(1), None);
        assert!(topology.numa_node(large_node).unwrap().cpus().is_empty());
        assert_eq!(
            topology
                .numa_node(large_node)
                .unwrap()
                .distances()
                .collect::<Vec<_>>(),
            [(0, 31), (2, 22), (large_node, 10)]
        );
        let empty = fixture.discover(&[]).unwrap();
        assert!(empty.cpus().is_empty());
        assert!(empty.caches().is_empty());
        assert_eq!(empty.physical_core_count(), 0);
        assert_eq!(empty.numa_nodes(), topology.numa_nodes());
    }

    #[test]
    fn optional_cache_fields_and_sharing_identity_are_preserved() {
        let fixture = Fixture::new();
        for cpu in 0..2 {
            fixture.cpu(cpu, &cpu.to_string(), "0-1", None);
            let path = fixture.cache(cpu, 0, (3, "Unified"), None, "0-1");
            fs::remove_file(path.join("size")).unwrap();
        }
        let topology = fixture.discover(&[0, 1]).unwrap();
        assert_eq!(topology.caches().len(), 1);
        assert_eq!(topology.caches()[0].id(), None);
        assert_eq!(topology.caches()[0].size_bytes(), None);
        assert_eq!(topology.data_llc(CpuId(0)), topology.data_llc(CpuId(1)));
    }

    #[test]
    fn llc_selection_handles_no_data_ambiguity_and_a_higher_unique_level() {
        let fixture = Fixture::new();
        fixture.cpu(0, "0", "0", None);
        assert!(fixture.discover(&[0]).unwrap().data_llc(CpuId(0)).is_none());
        fixture.cache(0, 0, (5, "Instruction"), Some(0), "0");
        assert!(fixture.discover(&[0]).unwrap().data_llc(CpuId(0)).is_none());
        fixture.cache(0, 1, (3, "Unified"), Some(0), "0");
        assert_eq!(
            fixture
                .discover(&[0])
                .unwrap()
                .data_llc(CpuId(0))
                .unwrap()
                .level(),
            3
        );
        fixture.cache(0, 2, (3, "Data"), Some(1), "0");
        assert!(fixture.discover(&[0]).unwrap().data_llc(CpuId(0)).is_none());
        fixture.cache(0, 3, (4, "Unified"), Some(2), "0");
        assert_eq!(
            fixture
                .discover(&[0])
                .unwrap()
                .data_llc(CpuId(0))
                .unwrap()
                .level(),
            4
        );
        assert!(CacheType::Unified.supports_instructions());
        assert!(!CacheType::Data.supports_instructions());
        assert!(!CacheType::Instruction.supports_data());
    }

    #[test]
    fn required_errors_do_not_return_partial_results_or_use_legacy_aliases() {
        let fixture = Fixture::new();
        fixture.cpu(0, "0", "0", None);
        fixture.cpu(1, "1", "1", None);
        let directory = fixture.root.join("cpu1/topology");
        fs::remove_file(directory.join("package_cpus_list")).unwrap();
        fs::write(directory.join("core_siblings_list"), "1").unwrap();
        assert_eq!(
            fixture.discover(&[0, 1]).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
        assert_eq!(
            fixture.discover(&[2]).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
        assert_eq!(
            fixture.discover(&[0, 0]).unwrap_err().raw_os_error(),
            Some(libc::EINVAL)
        );
    }

    #[test]
    fn optional_file_errors_other_than_not_found_propagate() {
        let fixture = Fixture::new();
        fixture.cpu(0, "0", "0", None);
        fs::create_dir(fixture.root.join("cpu0/topology/die_cpus_list")).unwrap();
        assert_ne!(
            fixture.discover(&[0]).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
    }

    #[test]
    fn parser_errors_propagate_without_partial_topology() {
        let fixture = Fixture::new();
        fixture.cpu(0, "0", "0", None);
        let directory = fixture.cache(0, 0, (1, "Data"), Some(0), "0");
        for (field, invalid, restored) in [
            ("type", "Bogus", "Data"),
            ("level", "Bogus", "1"),
            ("id", "Bogus", "0"),
            ("size", "18446744073709551615M", "32K"),
            ("shared_cpu_list", "4-2", "0"),
        ] {
            fs::write(directory.join(field), invalid).unwrap();
            assert_eq!(
                fixture.discover(&[0]).unwrap_err().kind(),
                io::ErrorKind::InvalidData,
                "{field}"
            );
            fs::write(directory.join(field), restored).unwrap();
        }
        for input in [
            CPU_SETSIZE.to_string(),
            format!("0-{CPU_SETSIZE}"),
            "not-a-number".to_owned(),
        ] {
            assert_eq!(
                parse_membership(&input).err().unwrap().kind(),
                io::ErrorKind::InvalidData
            );
        }
        assert_eq!(
            parse_membership("0,2-4")
                .unwrap()
                .iter()
                .collect::<Vec<_>>(),
            ids(&[0, 2, 3, 4])
        );
        assert_eq!(parse_cache_size("1M").unwrap(), 1024 * 1024);
        assert_eq!(parse_cache_size("4096").unwrap(), 4096);
    }

    #[test]
    fn invalid_numa_rows_are_not_silently_truncated() {
        let fixture = Fixture::new();
        fs::write(fixture.nodes.join("online"), "0,2").unwrap();
        fixture.node(0, "", "10");
        assert_eq!(
            fixture.discover(&[]).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        fixture.node(0, "", "10 21 99");
        assert_eq!(
            fixture.discover(&[]).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        fixture.node(0, "", "10 bad");
        assert_eq!(
            fixture.discover(&[]).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }
}
