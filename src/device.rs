//! Targeted cold PCI and network observations.
//! MSI vectors, queue indices, CPU masks and NUMA identities remain distinct.
use crate::{
    AffinityMask, DiscoveryLimits, Observation,
    linux_io::{Reader, cpu_list, hex_cpu_mask, hex_words, input, invalid, limit, number, observe},
};
use std::{
    fs, io,
    path::{Path, PathBuf},
};

/// Reads only `<device>/numa_node`. Missing or -1 means unknown, never node 0.
pub fn device_numa_node(device: &Path) -> io::Result<Option<usize>> {
    let result = Reader::new(DiscoveryLimits::default().metadata_bytes)
        .read(&device.join("numa_node"), node);
    match result {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        other => other,
    }
}
fn node(text: &str) -> io::Result<Option<usize>> {
    match number::<i32>(text)? {
        -1 => Ok(None),
        value if value >= 0 => Ok(Some(value as usize)),
        _ => Err(invalid()),
    }
}

/// Allocated PCI interrupt signaling mode. It does not encode a NIC queue ID.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MsiMode {
    /// MSI signaling.
    Msi,
    /// MSI-X signaling.
    Msix,
}
/// Positively observed allocated vector.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PciVector {
    /// Linux IRQ number, not hardware vector/queue/CPU index.
    pub irq: u32,
    /// Observed device MSI/MSI-X mode.
    pub mode: MsiMode,
}

/// Observed identity for conditional IRQ changes, not an incarnation guarantee.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PciIdentity {
    pub(crate) path: PathBuf,
    bdf: String,
    vendor: u16,
    device: u16,
    driver: Option<String>,
}
impl PciIdentity {
    /// Canonical sysfs device directory.
    pub fn path(&self) -> &Path {
        &self.path
    }
    /// PCI domain:bus:slot.function name.
    pub fn bdf(&self) -> &str {
        &self.bdf
    }
    /// Reported vendor ID.
    pub fn vendor(&self) -> u16 {
        self.vendor
    }
    /// Reported device ID.
    pub fn device(&self) -> u16 {
        self.device
    }
    /// Bound driver's name, when a driver link exists.
    pub fn driver(&self) -> Option<&str> {
        self.driver.as_deref()
    }
}

/// Optional device fields. Identity alone is always captured by the richer API.
#[derive(Debug, Clone, Copy, Default)]
pub struct DeviceFields {
    /// Read the reported NUMA node.
    pub numa: bool,
    /// Read the reported local list, which may be an all-online fallback.
    pub local_cpus: bool,
    /// Enumerate allocated MSI vectors and optional legacy/first-MSI scalar.
    pub irqs: bool,
}

/// Immutable requested PCI facts. Capturing this never changes host state.
#[derive(Debug, Clone)]
pub struct DeviceSnapshot {
    pub(crate) identity: PciIdentity,
    /// Reported device node; a value of `None` is explicitly unknown.
    pub numa_node: Observation<Option<usize>>,
    /// Reported local list, not proof of locality when the node is unknown.
    pub local_cpus: Observation<AffinityMask>,
    /// Allocated vectors, sorted by Linux IRQ number.
    pub vectors: Observation<Box<[PciVector]>>,
    /// Raw scalar reported only when vector enumeration is absent/empty.
    /// This is not proof of INTx mode, exclusivity, or an MSI-X inventory.
    pub legacy_irq: Observation<u32>,
}
impl DeviceSnapshot {
    /// Borrows the captured PCI identity.
    pub fn identity(&self) -> &PciIdentity {
        &self.identity
    }
}

fn hex_id(text: &str) -> io::Result<u16> {
    u16::from_str_radix(text.strip_prefix("0x").unwrap_or(text), 16).map_err(|_| invalid())
}
fn bdf_valid(text: &str) -> bool {
    let Some((domain, rest)) = text.split_once(':') else {
        return false;
    };
    let Some((bus, rest)) = rest.split_once(':') else {
        return false;
    };
    let Some((slot, function)) = rest.split_once('.') else {
        return false;
    };
    (4..=8).contains(&domain.len())
        && u32::from_str_radix(domain, 16).is_ok()
        && bus.len() == 2
        && u8::from_str_radix(bus, 16).is_ok()
        && slot.len() == 2
        && u8::from_str_radix(slot, 16).is_ok_and(|v| v < 32)
        && function.len() == 1
        && u8::from_str_radix(function, 16).is_ok_and(|v| v < 8)
}

/// Discovers one explicit PCI path/BDF directory and only requested fields.
/// Interface callers may supply `/sys/class/net/IFACE/device`; non-PCI or
/// unresolved devices fail rather than being guessed from interface names.
pub fn discover_pci_device(
    device: &Path,
    fields: DeviceFields,
    limits: DiscoveryLimits,
) -> io::Result<DeviceSnapshot> {
    let mut reader = Reader::new(limits.metadata_bytes);
    let mut identity = pci_identity(fs::canonicalize(device)?, &mut reader)?;
    let path = &mut identity.path;
    let numa_node = if fields.numa {
        observe(reader.field(path, "numa_node", node))
    } else {
        Observation::NotRequested
    };
    let local_cpus = if fields.local_cpus {
        observe(reader.field(path, "local_cpulist", cpu_list))
    } else {
        Observation::NotRequested
    };
    let vectors = if fields.irqs {
        observe(pci_vectors(&mut reader, path, limits.irqs))
    } else {
        Observation::NotRequested
    };
    let legacy_irq = if fields.irqs && vectors.value().is_none_or(|values| values.is_empty()) {
        observe(reader.field(path, "irq", number))
    } else {
        Observation::NotRequested
    };
    Ok(DeviceSnapshot {
        identity,
        numa_node,
        local_cpus,
        vectors,
        legacy_irq,
    })
}

fn pci_identity(mut path: PathBuf, reader: &mut Reader) -> io::Result<PciIdentity> {
    let bdf = path
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| bdf_valid(name))
        .ok_or_else(|| io::Error::from(io::ErrorKind::Unsupported))?
        .to_owned();
    let vendor = reader.field(&mut path, "vendor", hex_id)?;
    let device_id = reader.field(&mut path, "device", hex_id)?;
    let driver = match fs::read_link(path.join("driver")) {
        Ok(link) => Some(
            link.file_name()
                .and_then(|name| name.to_str())
                .ok_or_else(invalid)?
                .to_owned(),
        ),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(error),
    };
    Ok(PciIdentity {
        path,
        bdf,
        vendor,
        device: device_id,
        driver,
    })
}

pub(crate) fn vector_identity(
    canonical: &Path,
    irq: u32,
    limits: DiscoveryLimits,
) -> io::Result<(PciIdentity, MsiMode)> {
    let mut reader = Reader::new(limits.metadata_bytes);
    let identity = pci_identity(canonical.to_owned(), &mut reader)?;
    let mut path = PathBuf::new();
    crate::linux_io::numbered_path(&canonical.join("msi_irqs"), "", irq as usize, &mut path);
    let mode = reader.read(&path, msi_mode)?;
    Ok((identity, mode))
}
fn msi_mode(text: &str) -> io::Result<MsiMode> {
    match text {
        "msi" => Ok(MsiMode::Msi),
        "msix" => Ok(MsiMode::Msix),
        _ => Err(invalid()),
    }
}

fn pci_vectors(reader: &mut Reader, device: &Path, max: usize) -> io::Result<Box<[PciVector]>> {
    let root = device.join("msi_irqs");
    let mut irqs = Vec::new();
    for entry in fs::read_dir(&root)? {
        if irqs.len() == max {
            return Err(limit());
        }
        let entry = entry?;
        irqs.push(number::<u32>(
            entry.file_name().to_str().ok_or_else(invalid)?,
        )?);
    }
    irqs.sort_unstable();
    let Some(&first) = irqs.first() else {
        return Ok(Box::new([]));
    };
    // MSI vs MSI-X mode is per device, not per interrupt.
    // Read one mode field, not identical text for every vector.
    let mode = reader.read(&root.join(first.to_string()), msi_mode)?;
    Ok(irqs
        .into_iter()
        .map(|irq| PciVector { irq, mode })
        .collect())
}

/// RX-queue selection bitmap. Its bit identities are not logical CPU IDs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueueBitmap(Box<[u32]>);
impl QueueBitmap {
    /// Tests an RX queue ID without allocation.
    pub fn contains(&self, queue: u32) -> bool {
        self.0
            .get(queue as usize / 32)
            .is_some_and(|word| word & (1 << (queue % 32)) != 0)
    }
    /// Borrows native-order bitmap words, least significant word first.
    pub fn words(&self) -> &[u32] {
        &self.0
    }
}

/// Requested interface field groups; unrequested groups perform no queue reads.
#[derive(Debug, Clone, Copy, Default)]
pub struct InterfaceFields {
    /// RX RPS CPU maps and per-queue RFS counts.
    pub rx: bool,
    /// TX XPS CPU maps and RX-queue maps.
    pub tx: bool,
    /// Interface threaded-NAPI flag.
    pub threaded: bool,
}
/// Requested steering observations for one kernel queue directory.
#[derive(Debug, Clone)]
pub struct QueueSteering {
    /// Queue index scoped to this interface and its RX/TX direction.
    pub id: u32,
    /// RPS map for RX or XPS map for TX. Zero is a reported empty map.
    pub cpus: Observation<AffinityMask>,
    /// RFS flow count for RX, not a CPU mask.
    pub rfs_flow_count: Observation<u32>,
    /// RX-queue map for TX, not a CPU mask.
    pub rx_queues: Observation<QueueBitmap>,
}
/// Frozen interface settings, not an inferred RSS/NAPI/IRQ map.
#[derive(Debug, Clone)]
pub struct NetworkSteeringSnapshot {
    /// Explicit interface name in the visible network namespace.
    pub interface: String,
    /// Interface identity at read time; not a generation guarantee.
    pub ifindex: u32,
    /// Requested interface threaded setting, independent of IRQ CPU placement.
    pub threaded: Observation<bool>,
    rx: Box<[QueueSteering]>,
    tx: Box<[QueueSteering]>,
}
impl NetworkSteeringSnapshot {
    /// Borrowed RX queue settings in numeric queue order.
    pub fn rx(&self) -> &[QueueSteering] {
        &self.rx
    }
    /// Borrowed TX queue settings in numeric queue order.
    pub fn tx(&self) -> &[QueueSteering] {
        &self.tx
    }
}

/// Reads an explicit interface's requested steering groups. No ethtool calls,
/// IRQ-name inference, traffic generation, or network setting changes occur.
pub fn inspect_interface(
    interface: &str,
    fields: InterfaceFields,
    limits: DiscoveryLimits,
) -> io::Result<NetworkSteeringSnapshot> {
    interface_at(Path::new("/sys/class/net"), interface, fields, limits)
}
fn interface_at(
    root: &Path,
    interface: &str,
    fields: InterfaceFields,
    limits: DiscoveryLimits,
) -> io::Result<NetworkSteeringSnapshot> {
    if interface.is_empty()
        || interface.len() >= libc::IF_NAMESIZE
        || interface.contains('/')
        || interface == "."
        || interface == ".."
    {
        return Err(input());
    }
    let mut path = root.join(interface);
    let mut reader = Reader::new(limits.metadata_bytes);
    let ifindex = reader.field(&mut path, "ifindex", number)?;
    let threaded = if fields.threaded {
        observe(reader.field(&mut path, "threaded", |text| match text {
            "0" => Ok(false),
            "1" => Ok(true),
            _ => Err(invalid()),
        }))
    } else {
        Observation::NotRequested
    };
    let mut rx = Vec::new();
    let mut tx = Vec::new();
    if fields.rx || fields.tx {
        for entry in fs::read_dir(path.join("queues"))? {
            let entry = entry?;
            let name = entry.file_name();
            let name = name.to_str().ok_or_else(invalid)?;
            let Some((direction, id)) = name.split_once('-') else {
                continue;
            };
            let receive = direction == "rx" && fields.rx;
            let transmit = direction == "tx" && fields.tx;
            if !receive && !transmit {
                continue;
            }
            if rx.len() + tx.len() == limits.queues {
                return Err(limit());
            }
            let id = number(id)?;
            let mut queue = entry.path();
            let cpus = observe(reader.field(
                &mut queue,
                if receive { "rps_cpus" } else { "xps_cpus" },
                hex_cpu_mask,
            ));
            let rfs_flow_count = if receive {
                observe(reader.field(&mut queue, "rps_flow_cnt", number))
            } else {
                Observation::NotRequested
            };
            let rx_queues = if transmit {
                observe(reader.field(&mut queue, "xps_rxqs", |text| {
                    Ok(QueueBitmap(
                        hex_words(text, limits.queues)?.into_boxed_slice(),
                    ))
                }))
            } else {
                Observation::NotRequested
            };
            let record = QueueSteering {
                id,
                cpus,
                rfs_flow_count,
                rx_queues,
            };
            if receive {
                rx.push(record);
            } else {
                tx.push(record);
            }
        }
    }
    rx.sort_unstable_by_key(|queue| queue.id);
    tx.sort_unstable_by_key(|queue| queue.id);
    Ok(NetworkSteeringSnapshot {
        interface: interface.into(),
        ifindex,
        threaded,
        rx: rx.into_boxed_slice(),
        tx: tx.into_boxed_slice(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn pci_unknown_node_and_vectors_are_not_queue_or_locality_inferences() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("0000:01:00.0");
        fs::create_dir_all(path.join("msi_irqs")).unwrap();
        for (field, value) in [
            ("vendor", "0x1234"),
            ("device", "0x5678"),
            ("numa_node", "-1"),
            ("local_cpulist", "0-31"),
            ("msi_irqs/99", "msix"),
            ("msi_irqs/4", "msix"),
        ] {
            fs::write(path.join(field), value).unwrap();
        }
        let data = discover_pci_device(
            &path,
            DeviceFields {
                numa: true,
                irqs: true,
                local_cpus: false,
            },
            DiscoveryLimits::default(),
        )
        .unwrap();
        assert_eq!(data.numa_node.value(), Some(&None));
        assert_eq!(data.local_cpus, Observation::NotRequested);
        assert_eq!(
            data.vectors
                .value()
                .unwrap()
                .iter()
                .map(|v| v.irq)
                .collect::<Vec<_>>(),
            [4, 99]
        );
        assert_eq!(data.legacy_irq, Observation::NotRequested);
        assert_eq!(device_numa_node(&path).unwrap(), None);
        fs::write(path.join("numa_node"), "-2").unwrap();
        assert!(device_numa_node(&path).is_err());
        assert!(
            discover_pci_device(
                &path,
                DeviceFields {
                    irqs: true,
                    ..DeviceFields::default()
                },
                DiscoveryLimits {
                    irqs: 1,
                    ..DiscoveryLimits::default()
                }
            )
            .unwrap()
            .vectors
            .value()
            .is_none()
        );
    }
    #[test]
    fn xps_rx_queue_identity_is_not_limited_by_cpu_capacity() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("eth0");
        fs::create_dir_all(path.join("queues/tx-3")).unwrap();
        fs::write(path.join("ifindex"), "12").unwrap();
        fs::write(path.join("queues/tx-3/xps_cpus"), "00000001,00000000").unwrap();
        // Queue 2048 is valid in the configured queue-bitmap resource domain.
        fs::write(
            path.join("queues/tx-3/xps_rxqs"),
            format!("1{}", ",00000000".repeat(64)),
        )
        .unwrap();
        let data = interface_at(
            dir.path(),
            "eth0",
            InterfaceFields {
                tx: true,
                ..InterfaceFields::default()
            },
            DiscoveryLimits::default(),
        )
        .unwrap();
        assert!(data.tx()[0].rx_queues.value().unwrap().contains(2048));
        assert!(
            data.tx()[0]
                .cpus
                .value()
                .unwrap()
                .contains(crate::CpuId::new(32).unwrap())
        );
        assert!(data.rx().is_empty());
        assert_eq!(data.threaded, Observation::NotRequested);
    }

    #[test]
    fn control_identity_reads_only_the_selected_vector_not_the_device_inventory() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("0000:01:00.0");
        fs::create_dir_all(path.join("msi_irqs")).unwrap();
        for (name, value) in [
            ("vendor", "0x1234"),
            ("device", "0x5678"),
            ("msi_irqs/11", "msix"),
            ("msi_irqs/999", "unrequested-invalid"),
            ("irq", "0"),
        ] {
            fs::write(path.join(name), value).unwrap();
        }
        let ((identity, mode), reads) = crate::linux_io::counted_reads(|| {
            vector_identity(
                &path,
                11,
                DiscoveryLimits {
                    irqs: 0,
                    ..DiscoveryLimits::default()
                },
            )
            .unwrap()
        });
        assert_eq!(identity.bdf(), "0000:01:00.0");
        assert_eq!(mode, MsiMode::Msix);
        assert_eq!(
            reads,
            [
                path.join("vendor"),
                path.join("device"),
                path.join("msi_irqs/11")
            ]
        );
        assert_eq!(
            vector_identity(&path, 12, DiscoveryLimits::default())
                .unwrap_err()
                .kind(),
            io::ErrorKind::NotFound
        );
    }
}
