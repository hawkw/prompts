// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Builds the disk bays from the nodes of the hardware topology.
//!
//! On Oxide boards the U.2 bays are `bay` nodes under the chassis and the
//! M.2 sockets are `slot` nodes, with slot type M.2, under the system
//! board. Other slots, such as CEM slots, are not disk bays. Instance
//! numbers differ between boards (the M.2s are `slot=26` and `27` on Gimlet
//! and `slot=22` and `23` on Cosmo), so bays are identified by node name and
//! slot type, and named by their labels.
//!
//! The `oxhc` enumerator fills in each bay from the device behind its PCIe
//! bridge (`topo_oxhc_enum_pcie_child` in illumos):
//!
//! - No device: the bay has no children.
//! - A device bound to `nvme`: the bay gets `binding/driver = "nvme"` and,
//!   if the disk enumerator succeeds, an `nvme` child with one `disk` child
//!   per namespace the nvme driver does not ignore.
//! - Any other device: a `board` child with an `ic` under it as a
//!   placeholder, carrying the device's driver, if any, and path.
//!   `binding/driver` is not set.
//!
//! [`assemble_bays`] handles each node in two steps. First it identifies the
//! node as a bay: whether it is a disk bay at all, of which kind, and at
//! which location. If it cannot identify a bay, it returns a
//! [`BayIdentError`] instead of any bays. Then it reads what is in the bay
//! from the bay's properties and its descendants. A problem there is
//! confined to that bay: the bay's [`ObservedBay::contents`] holds the first
//! problem found.
//!
//! The illumos module reads the topology into [`TopoNode`]s; everything
//! here is plain data manipulation so it can be tested anywhere.

// The topology is only read on illumos.
#![cfg_attr(not(target_os = "illumos"), allow(dead_code))]

use crate::DiskLocation;
use crate::disk_bay::{
    BayContents, BayProblem, ObservedBay, ObservedNamespace, ObservedOccupant,
};
use crate::nvme_instance::NvmeInstance;
use crate::topo_nodes::{BayProps, NodeKey, Prop, TopoNode, TopoNodeKind};
use sled_agent_types::disk::DiskVariant;
use slog::{Logger, debug, warn};
use std::collections::HashMap;

#[cfg(target_os = "illumos")]
use libtopo::hc::TOPO_SLOT_TYPE_M2;
// Stand-in so classification can be tested off illumos.
#[cfg(not(target_os = "illumos"))]
const TOPO_SLOT_TYPE_M2: u32 = 3;

/// A bay that cannot be identified, which fails the whole read: a bay left
/// out of a successful read would look like one the topology no longer has.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub(crate) enum BayIdentError {
    #[error("topology node {node} has an empty location label")]
    EmptyLabel { node: String },

    #[error(
        "could not read the location label of topology node {node}: {error}"
    )]
    UnreadableLabel { node: String, error: String },

    #[error(
        "topology node {node} has location \"{location}\", as does another \
         bay"
    )]
    DuplicateLocation { node: String, location: DiskLocation },

    #[error("could not read the slot type of topology node {node}: {error}")]
    SlotType { node: String, error: String },
}

/// Returns every disk bay among `nodes`, in the order of `nodes`, with what
/// the topology found behind each one.
///
/// A node belongs to a bay through its parent: an `nvme` or `board` node
/// directly under the bay, a `disk` under that `nvme`, or an `ic` under that
/// `board`. Nodes anywhere else are ignored.
///
/// # Errors
///
/// Fails if a bay cannot be identified; see [`BayIdentError`]. A bay that
/// the topology only partly describes, or whose nodes could not be read, is
/// still returned, with the problem in [`ObservedBay::contents`].
pub(crate) fn assemble_bays(
    log: &Logger,
    nodes: &[TopoNode],
) -> Result<Vec<ObservedBay>, BayIdentError> {
    let children = Children::index(nodes);
    let mut bays: Vec<ObservedBay> = Vec::new();
    for node in nodes {
        let Some((kind, props)) = bay_kind(node)? else {
            continue;
        };
        let location = identify_bay(&node.key, &props.label, &bays)?;
        let contents = read_contents(log, &children, node, props);
        bays.push(ObservedBay {
            location,
            kind,
            // `None` if the property cannot be read, which also makes
            // `contents` an `Err`.
            binding_driver: props.binding_driver.clone().ok().flatten(),
            contents,
        });
    }
    Ok(bays)
}

/// The children of each topology node, in walk order: the order in which they
/// appear in the node list.
struct Children<'a>(HashMap<&'a NodeKey, Vec<&'a TopoNode>>);

impl<'a> Children<'a> {
    fn index(nodes: &'a [TopoNode]) -> Self {
        let mut children: HashMap<&NodeKey, Vec<&TopoNode>> = HashMap::new();
        for node in nodes {
            if let Some(parent) = &node.parent {
                children.entry(parent).or_default().push(node);
            }
        }
        Self(children)
    }

    fn of(&self, node: &TopoNode) -> &[&'a TopoNode] {
        self.0.get(&node.key).map(Vec::as_slice).unwrap_or(&[])
    }
}

/// Returns the kind of disk bay `node` is, with the bay's properties, or
/// `None` if `node` is not a disk bay.
///
/// Fails if `node` is a slot whose type cannot be read, since there is then
/// no telling whether it is an M.2 bay.
fn bay_kind(
    node: &TopoNode,
) -> Result<Option<(DiskVariant, &BayProps)>, BayIdentError> {
    match &node.kind {
        TopoNodeKind::Bay(props) => Ok(Some((DiskVariant::U2, props))),
        TopoNodeKind::Slot { slot_type, props } => match slot_type {
            Ok(Some(TOPO_SLOT_TYPE_M2)) => Ok(Some((DiskVariant::M2, props))),
            Ok(_) => Ok(None),
            Err(error) => Err(BayIdentError::SlotType {
                node: node.key.to_string(),
                error: error.clone(),
            }),
        },
        _ => Ok(None),
    }
}

/// Returns a bay's location, from its label. The label must be readable,
/// non-empty, and different from the location of every bay in `bays`.
fn identify_bay(
    key: &NodeKey,
    label: &Result<String, String>,
    bays: &[ObservedBay],
) -> Result<DiskLocation, BayIdentError> {
    let location = match label {
        Ok(label) if !label.is_empty() => DiskLocation::new(label.clone()),
        Ok(_) => {
            return Err(BayIdentError::EmptyLabel { node: key.to_string() });
        }
        Err(error) => {
            return Err(BayIdentError::UnreadableLabel {
                node: key.to_string(),
                error: error.clone(),
            });
        }
    };
    if bays.iter().any(|bay| bay.location == location) {
        return Err(BayIdentError::DuplicateLocation {
            node: key.to_string(),
            location,
        });
    }
    Ok(location)
}

/// Reads what is in a bay from the bay's properties and its descendants.
///
/// If the topology does not fully describe the bay, returns the first
/// problem found, looking in this order:
///
/// 1. The bay's `binding/slot`, then its `binding/driver`.
/// 2. Each `nvme` or `board` child of the bay, in walk order: first the
///    child's own properties; then [`BayProblem::MultipleOccupants`], if an
///    earlier child already occupies the bay; then the child's own children,
///    in walk order.
/// 3. [`BayProblem::NvmeNotEnumerated`], if the bay is empty even though the
///    device behind it is bound to `nvme`.
fn read_contents(
    log: &Logger,
    children: &Children<'_>,
    bay: &TopoNode,
    props: &BayProps,
) -> Result<BayContents, BayProblem> {
    let mut contents = read_binding(&bay.key, props).map(|pcie_slot| {
        BayContents { pcie_slot, occupant: ObservedOccupant::Empty }
    });

    for child in children.of(bay) {
        // The loop reads every occupant node, even after the bay has a
        // problem, because `read_nvme` logs an `nvme` node whose instance
        // cannot be used.
        let occupant = match &child.kind {
            TopoNodeKind::Nvme { instance, driver, devfs_path } => {
                read_nvme(log, &child.key, instance, driver, devfs_path)
            }
            // oxhc's placeholder for a device not bound to `nvme`; see the
            // module docs.
            TopoNodeKind::Board => {
                Ok(ObservedOccupant::Other { driver: None, devfs_path: None })
            }
            _ => continue,
        };
        // Only the first problem found is recorded in `contents`.
        if let Ok(found) = &mut contents {
            let added = occupant.and_then(|occupant| {
                add_occupant(children, found, child, occupant)
            });
            if let Err(problem) = added {
                contents = Err(problem);
            }
        }
    }

    let contents = contents?;
    let bound_to_nvme = matches!(
        &props.binding_driver,
        Ok(Some(driver)) if driver == "nvme"
    );
    if contents.occupant == ObservedOccupant::Empty && bound_to_nvme {
        // The topology found an NVMe device behind the bridge, and said so
        // on the bay, but its disk enumerator produced nothing.
        return Err(BayProblem::NvmeNotEnumerated);
    }
    Ok(contents)
}

/// Reads a bay's `binding` properties, and returns the PCIe slot number of
/// the bridge behind the bay.
///
/// [`ObservedBay::binding_driver`] holds the value of `binding/driver`; here
/// it only matters whether the property could be read. A problem with
/// `binding/slot` is reported ahead of one with `binding/driver`.
fn read_binding(key: &NodeKey, props: &BayProps) -> Result<i64, BayProblem> {
    let slot =
        read_prop(key, &props.binding_slot)?.ok_or(BayProblem::NoPcieSlot)?;
    read_prop(key, &props.binding_driver)?;
    Ok(i64::from(slot))
}

/// Makes `occupant`, read from `node`, the bay's occupant, and then completes
/// it from `node`'s children: each `disk` under an `nvme` node is one of the
/// controller's namespaces, and an `ic` under a `board` node is the device
/// the placeholder stands for. If a `board` has several `ic`s, the last one
/// is kept. Other children are ignored.
///
/// Fails if the bay already has an occupant, or if one of the `disk` or `ic`
/// children it reads has a problem.
fn add_occupant(
    children: &Children<'_>,
    contents: &mut BayContents,
    node: &TopoNode,
    mut occupant: ObservedOccupant,
) -> Result<(), BayProblem> {
    if contents.occupant != ObservedOccupant::Empty {
        return Err(BayProblem::MultipleOccupants);
    }
    for child in children.of(node) {
        match (&mut occupant, &child.kind) {
            (
                ObservedOccupant::Nvme { namespaces, .. },
                TopoNodeKind::Disk {
                    manufacturer,
                    model,
                    serial,
                    devfs_path,
                    logical_disk,
                },
            ) => {
                namespaces.push(read_namespace(
                    &child.key,
                    manufacturer,
                    model,
                    serial,
                    devfs_path,
                    logical_disk,
                )?);
            }
            (
                ObservedOccupant::Other { driver, devfs_path },
                TopoNodeKind::Ic { driver: ic_driver, devfs_path: ic_path },
            ) => {
                *driver = read_prop(&child.key, ic_driver)?;
                *devfs_path = read_prop(&child.key, ic_path)?;
            }
            _ => {}
        }
    }
    contents.occupant = occupant;
    Ok(())
}

/// Reads the NVMe controller that an `nvme` node describes, without its
/// namespaces.
///
/// A problem with `io/driver` is reported ahead of one with
/// `io/devfs-path`, and both ahead of a missing or unusable instance.
fn read_nvme(
    log: &Logger,
    key: &NodeKey,
    instance: &Prop<u32>,
    driver: &Prop<String>,
    devfs_path: &Prop<String>,
) -> Result<ObservedOccupant, BayProblem> {
    let driver = read_prop(key, driver)?;
    let devfs_path = read_prop(key, devfs_path)?;
    let instance = nvme_instance(log, key, instance)
        .ok_or(BayProblem::NvmeWithoutInstance)?;
    Ok(ObservedOccupant::Nvme {
        instance,
        driver,
        devfs_path,
        namespaces: Vec::new(),
    })
}

/// The driver instance of an `nvme` node, or `None`, with a log line, if it
/// has none or it cannot be used.
fn nvme_instance(
    log: &Logger,
    key: &NodeKey,
    instance: &Prop<u32>,
) -> Option<NvmeInstance> {
    let value = match instance {
        Ok(Some(value)) => *value,
        Ok(None) => {
            debug!(
                log,
                "nvme topology node has no io/instance property";
                "node" => %key,
            );
            return None;
        }
        Err(error) => {
            warn!(
                log,
                "ignoring nvme topology node with unreadable io/instance";
                "node" => %key,
                "err" => error,
            );
            return None;
        }
    };
    match NvmeInstance::from_topo(value) {
        Ok(instance) => Some(instance),
        Err(err) => {
            warn!(
                log,
                "ignoring nvme topology node with unusable instance";
                "node" => %key,
                "err" => %err,
            );
            None
        }
    }
}

/// Reads the NVMe namespace that a `disk` node describes.
///
/// Every property must be readable, and every one but `logical_disk` must be
/// set. An unreadable property is reported ahead of a missing one; among
/// several of the same sort, the first in parameter order is reported.
fn read_namespace(
    key: &NodeKey,
    manufacturer: &Prop<String>,
    model: &Prop<String>,
    serial: &Prop<String>,
    devfs_path: &Prop<String>,
    logical_disk: &Prop<String>,
) -> Result<ObservedNamespace, BayProblem> {
    let manufacturer = read_prop(key, manufacturer)?;
    let model = read_prop(key, model)?;
    let serial = read_prop(key, serial)?;
    let devfs_path = read_prop(key, devfs_path)?;
    let logical_disk = read_prop(key, logical_disk)?;

    let required = |value: Option<String>, property: &str| {
        value.ok_or_else(|| BayProblem::IncompleteDisk {
            node: key.to_string(),
            property: property.to_string(),
        })
    };
    Ok(ObservedNamespace {
        manufacturer: required(manufacturer, "storage/manufacturer")?,
        model: required(model, "storage/model")?,
        serial: required(serial, "storage/serial-number")?,
        devfs_path: required(devfs_path, "io/devfs-path")?,
        logical_disk,
    })
}

/// Returns a property's value, if it is set, or, if it could not be read, a
/// problem naming the node it belongs to.
fn read_prop<T: Clone>(
    key: &NodeKey,
    prop: &Prop<T>,
) -> Result<Option<T>, BayProblem> {
    prop.clone()
        .map_err(|error| BayProblem::Topology { node: key.to_string(), error })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "illumos")]
    use libtopo::hc::TOPO_SLOT_TYPE_CEM;
    // Stand-in off illumos; must differ from `TOPO_SLOT_TYPE_M2`.
    #[cfg(not(target_os = "illumos"))]
    const TOPO_SLOT_TYPE_CEM: u32 = 4;

    fn log() -> Logger {
        Logger::root(slog::Discard, slog::o!())
    }

    /// Topology nodes in walk order. Each key's parent is the key without
    /// its last component.
    #[derive(Default)]
    struct Tree(Vec<TopoNode>);

    impl Tree {
        fn add(mut self, key: &str, kind: TopoNodeKind) -> Self {
            let parent = key.rsplit_once('/').map(|(p, _)| NodeKey::new(p));
            self.0.push(TopoNode { key: NodeKey::new(key), parent, kind });
            self
        }

        fn assemble(&self) -> Result<Vec<ObservedBay>, BayIdentError> {
            assemble_bays(&log(), &self.0)
        }

        /// The only bay in the tree.
        fn bay(&self) -> ObservedBay {
            let mut bays = self.assemble().unwrap();
            assert_eq!(bays.len(), 1, "{bays:?}");
            bays.pop().unwrap()
        }
    }

    const N3: &str = "chassis[0]/bay[3]";
    const N3_NVME: &str = "chassis[0]/bay[3]/nvme[0]";
    const N3_DISK: &str = "chassis[0]/bay[3]/nvme[0]/disk[0]";
    const N3_BOARD: &str = "chassis[0]/bay[3]/board[0]";
    const N3_IC: &str = "chassis[0]/bay[3]/board[0]/ic[0]";

    fn u2(label: &str, driver: Option<&str>) -> TopoNodeKind {
        TopoNodeKind::Bay(BayProps {
            label: Ok(label.to_string()),
            binding_driver: Ok(driver.map(str::to_string)),
            binding_slot: Ok(Some(3)),
        })
    }

    fn slot(label: &str, slot_type: Prop<u32>) -> TopoNodeKind {
        TopoNodeKind::Slot {
            slot_type,
            props: BayProps {
                label: Ok(label.to_string()),
                binding_driver: Ok(None),
                binding_slot: Ok(Some(17)),
            },
        }
    }

    fn nvme_bay() -> TopoNodeKind {
        u2("N3", Some("nvme"))
    }

    fn nvme(instance: u32) -> TopoNodeKind {
        TopoNodeKind::Nvme {
            instance: Ok(Some(instance)),
            driver: Ok(Some("nvme".to_string())),
            devfs_path: Ok(Some("/pci@0,0/pci1344,3100@0".to_string())),
        }
    }

    fn disk(serial: &str) -> TopoNodeKind {
        TopoNodeKind::Disk {
            manufacturer: Ok(Some("NVMe".to_string())),
            model: Ok(Some("Micron_7450".to_string())),
            serial: Ok(Some(serial.to_string())),
            devfs_path: Ok(Some("/pci@0,0/pci1344,3100@0/blkdev@w0,0".into())),
            logical_disk: Ok(Some("c1t0d0".to_string())),
        }
    }

    fn ic(driver: Option<&str>, devfs_path: Option<&str>) -> TopoNodeKind {
        TopoNodeKind::Ic {
            driver: Ok(driver.map(str::to_string)),
            devfs_path: Ok(devfs_path.map(str::to_string)),
        }
    }

    fn problem(bay: &ObservedBay) -> &BayProblem {
        bay.contents.as_ref().expect_err("bay should be unreadable")
    }

    fn occupant(bay: &ObservedBay) -> &ObservedOccupant {
        &bay.contents.as_ref().expect("bay should be readable").occupant
    }

    fn namespaces(bay: &ObservedBay) -> &[ObservedNamespace] {
        match occupant(bay) {
            ObservedOccupant::Nvme { namespaces, .. } => namespaces,
            other => panic!("expected an nvme occupant, found {other:?}"),
        }
    }

    #[test]
    fn empty_bay() {
        let bay = Tree::default().add(N3, u2("N3", None)).bay();
        assert_eq!(bay.location.as_str(), "N3");
        assert_eq!(bay.kind, DiskVariant::U2);
        assert_eq!(bay.binding_driver, None);
        assert_eq!(
            bay.contents,
            Ok(BayContents { pcie_slot: 3, occupant: ObservedOccupant::Empty })
        );
    }

    #[test]
    fn nvme_disk() {
        let bay = Tree::default()
            .add(N3, nvme_bay())
            .add(N3_NVME, nvme(4))
            .add(N3_DISK, disk("S1"))
            .bay();
        assert_eq!(bay.binding_driver.as_deref(), Some("nvme"));
        let ObservedOccupant::Nvme { instance, driver, devfs_path, namespaces } =
            occupant(&bay)
        else {
            panic!("expected an nvme occupant: {bay:?}");
        };
        assert_eq!(*instance, NvmeInstance::from_topo(4).unwrap());
        assert_eq!(driver.as_deref(), Some("nvme"));
        assert_eq!(devfs_path.as_deref(), Some("/pci@0,0/pci1344,3100@0"));
        assert_eq!(
            namespaces,
            &[ObservedNamespace {
                manufacturer: "NVMe".to_string(),
                model: "Micron_7450".to_string(),
                serial: "S1".to_string(),
                devfs_path: "/pci@0,0/pci1344,3100@0/blkdev@w0,0".to_string(),
                logical_disk: Some("c1t0d0".to_string()),
            }]
        );
    }

    #[test]
    fn every_namespace_is_recorded_in_order() {
        let bay = Tree::default()
            .add(N3, nvme_bay())
            .add(N3_NVME, nvme(4))
            .add(N3_DISK, disk("S1"))
            .add("chassis[0]/bay[3]/nvme[0]/disk[1]", disk("S2"))
            .bay();
        let serials: Vec<_> =
            namespaces(&bay).iter().map(|ns| ns.serial.as_str()).collect();
        assert_eq!(serials, ["S1", "S2"]);
    }

    #[test]
    fn logical_disk_is_optional() {
        let mut no_link = disk("S1");
        if let TopoNodeKind::Disk { logical_disk, .. } = &mut no_link {
            *logical_disk = Ok(None);
        }
        let bay = Tree::default()
            .add(N3, nvme_bay())
            .add(N3_NVME, nvme(4))
            .add(N3_DISK, no_link)
            .bay();
        assert_eq!(namespaces(&bay)[0].logical_disk, None);
    }

    #[test]
    fn m2_slots_are_bays_and_other_slots_are_not() {
        let bays = Tree::default()
            .add(
                "chassis[0]/systemboard[0]/slot[0]",
                slot("M.2 East", Ok(Some(TOPO_SLOT_TYPE_M2))),
            )
            .add("chassis[0]/systemboard[0]/slot[1]", slot("No type", Ok(None)))
            .add(
                "chassis[0]/systemboard[0]/slot[5]",
                slot("CEM 5", Ok(Some(TOPO_SLOT_TYPE_CEM))),
            )
            .add(
                "chassis[0]/systemboard[0]/slot[5]/board[0]",
                TopoNodeKind::Board,
            )
            .add(
                "chassis[0]/systemboard[0]/slot[5]/board[0]/ic[0]",
                ic(Some("max5970"), None),
            )
            .assemble()
            .unwrap();
        assert_eq!(bays.len(), 1);
        assert_eq!(bays[0].location.as_str(), "M.2 East");
        assert_eq!(bays[0].kind, DiskVariant::M2);
        assert_eq!(occupant(&bays[0]), &ObservedOccupant::Empty);
    }

    #[test]
    fn nvme_outside_a_bay_is_ignored() {
        let bays = Tree::default()
            .add(N3, u2("N3", None))
            .add("chassis[0]/systemboard[0]/slot[5]/nvme[0]", nvme(9))
            .add("chassis[0]/systemboard[0]/slot[5]/nvme[0]/disk[0]", disk("X"))
            .assemble()
            .unwrap();
        assert_eq!(bays.len(), 1);
        assert_eq!(occupant(&bays[0]), &ObservedOccupant::Empty);
    }

    #[test]
    fn placeholder_device() {
        let bay = Tree::default()
            .add(N3, u2("N3", Some("pciex8086,1234")))
            .add(N3_BOARD, TopoNodeKind::Board)
            .add(N3_IC, ic(Some("pciex8086,1234"), Some("/pci@0,0/x@0")))
            .bay();
        assert_eq!(
            occupant(&bay),
            &ObservedOccupant::Other {
                driver: Some("pciex8086,1234".to_string()),
                devfs_path: Some("/pci@0,0/x@0".to_string()),
            }
        );
    }

    #[test]
    fn placeholder_without_ic() {
        let bay = Tree::default()
            .add(N3, u2("N3", None))
            .add(N3_BOARD, TopoNodeKind::Board)
            .bay();
        assert_eq!(
            occupant(&bay),
            &ObservedOccupant::Other { driver: None, devfs_path: None }
        );
    }

    #[test]
    fn two_occupants() {
        let bay = Tree::default()
            .add(N3, nvme_bay())
            .add(N3_NVME, nvme(4))
            .add(N3_BOARD, TopoNodeKind::Board)
            .bay();
        assert_eq!(problem(&bay), &BayProblem::MultipleOccupants);
    }

    #[test]
    fn nvme_without_a_usable_instance() {
        let instances = [Ok(None), Ok(Some(1 << 31)), Err("bad".to_string())];
        for instance in instances {
            let mut node = nvme(0);
            if let TopoNodeKind::Nvme { instance: i, .. } = &mut node {
                *i = instance.clone();
            }
            let bay = Tree::default()
                .add(N3, nvme_bay())
                .add(N3_NVME, node)
                .add(N3_DISK, disk("S1"))
                .bay();
            assert_eq!(
                problem(&bay),
                &BayProblem::NvmeWithoutInstance,
                "instance {instance:?}"
            );
        }
    }

    #[test]
    fn incomplete_disk_names_the_first_missing_property() {
        let cases = [
            ("storage/manufacturer", 0),
            ("storage/model", 1),
            ("storage/serial-number", 2),
            ("io/devfs-path", 3),
        ];
        for (property, index) in cases {
            let mut node = disk("S1");
            if let TopoNodeKind::Disk {
                manufacturer,
                model,
                serial,
                devfs_path,
                ..
            } = &mut node
            {
                *[manufacturer, model, serial, devfs_path][index] = Ok(None);
            }
            let bay = Tree::default()
                .add(N3, nvme_bay())
                .add(N3_NVME, nvme(4))
                .add(N3_DISK, node)
                .bay();
            assert_eq!(
                problem(&bay),
                &BayProblem::IncompleteDisk {
                    node: N3_DISK.to_string(),
                    property: property.to_string(),
                }
            );
        }
    }

    #[test]
    fn unreadable_property_beats_missing_one() {
        let mut node = disk("S1");
        if let TopoNodeKind::Disk { manufacturer, logical_disk, .. } = &mut node
        {
            *manufacturer = Ok(None);
            *logical_disk = Err("type mismatch".to_string());
        }
        let bay = Tree::default()
            .add(N3, nvme_bay())
            .add(N3_NVME, nvme(4))
            .add(N3_DISK, node)
            .bay();
        assert_eq!(
            problem(&bay),
            &BayProblem::Topology {
                node: N3_DISK.to_string(),
                error: "type mismatch".to_string(),
            }
        );
    }

    #[test]
    fn unreadable_node_affects_only_its_bay() {
        let mut broken = nvme(4);
        if let TopoNodeKind::Nvme { driver, .. } = &mut broken {
            *driver = Err("type mismatch".to_string());
        }
        let bays = Tree::default()
            .add(N3, nvme_bay())
            .add(N3_NVME, broken)
            .add(N3_DISK, disk("S1"))
            .add("chassis[0]/bay[4]", u2("N4", Some("nvme")))
            .add("chassis[0]/bay[4]/nvme[0]", nvme(5))
            .add("chassis[0]/bay[4]/nvme[0]/disk[0]", disk("S2"))
            .assemble()
            .unwrap();
        assert_eq!(
            problem(&bays[0]),
            &BayProblem::Topology {
                node: N3_NVME.to_string(),
                error: "type mismatch".to_string(),
            }
        );
        assert_eq!(namespaces(&bays[1])[0].serial, "S2");
    }

    #[test]
    fn unreadable_ic() {
        let mut broken = ic(None, None);
        if let TopoNodeKind::Ic { devfs_path, .. } = &mut broken {
            *devfs_path = Err("type mismatch".to_string());
        }
        let bay = Tree::default()
            .add(N3, u2("N3", None))
            .add(N3_BOARD, TopoNodeKind::Board)
            .add(N3_IC, broken)
            .bay();
        assert!(
            matches!(problem(&bay), BayProblem::Topology { node, .. } if node == N3_IC),
            "{bay:?}"
        );
    }

    #[test]
    fn first_problem_in_walk_order_wins() {
        // The walk visits the nvme's disk before the bay's second occupant.
        let bay = Tree::default()
            .add(N3, nvme_bay())
            .add(N3_NVME, nvme(4))
            .add(
                N3_DISK,
                TopoNodeKind::Disk {
                    manufacturer: Err("first".to_string()),
                    model: Ok(None),
                    serial: Ok(None),
                    devfs_path: Ok(None),
                    logical_disk: Ok(None),
                },
            )
            .add(N3_BOARD, TopoNodeKind::Board)
            .bay();
        assert_eq!(
            problem(&bay),
            &BayProblem::Topology {
                node: N3_DISK.to_string(),
                error: "first".to_string(),
            }
        );
    }

    #[test]
    fn nvme_not_enumerated() {
        let bay = Tree::default().add(N3, nvme_bay()).bay();
        assert_eq!(problem(&bay), &BayProblem::NvmeNotEnumerated);

        // Without `binding/driver = "nvme"` an empty bay is just empty.
        let bay = Tree::default().add(N3, u2("N3", Some("other"))).bay();
        assert_eq!(occupant(&bay), &ObservedOccupant::Empty);
    }

    #[test]
    fn bay_binding_problems() {
        let bay_with = |driver: Prop<String>, slot: Prop<u32>| {
            Tree::default()
                .add(
                    N3,
                    TopoNodeKind::Bay(BayProps {
                        label: Ok("N3".to_string()),
                        binding_driver: driver,
                        binding_slot: slot,
                    }),
                )
                .bay()
        };
        let topology = |error: &str| BayProblem::Topology {
            node: N3.to_string(),
            error: error.to_string(),
        };

        let bay = bay_with(Ok(None), Ok(None));
        assert_eq!(problem(&bay), &BayProblem::NoPcieSlot);

        let bay = bay_with(Ok(None), Err("slot".to_string()));
        assert_eq!(problem(&bay), &topology("slot"));

        let bay = bay_with(Err("driver".to_string()), Ok(Some(3)));
        assert_eq!(problem(&bay), &topology("driver"));
        assert_eq!(bay.binding_driver, None);

        // The slot's problem is reported before the driver's.
        let bay = bay_with(Err("driver".to_string()), Err("slot".to_string()));
        assert_eq!(problem(&bay), &topology("slot"));
    }

    #[test]
    fn unidentifiable_bays_fail_the_read() {
        let labelled = |label: Result<String, String>| {
            TopoNodeKind::Bay(BayProps {
                label,
                binding_driver: Ok(None),
                binding_slot: Ok(Some(3)),
            })
        };

        let err = Tree::default()
            .add(N3, labelled(Ok(String::new())))
            .assemble()
            .unwrap_err();
        assert_eq!(err, BayIdentError::EmptyLabel { node: N3.to_string() });

        let err = Tree::default()
            .add(N3, labelled(Err("no label".to_string())))
            .assemble()
            .unwrap_err();
        assert_eq!(
            err,
            BayIdentError::UnreadableLabel {
                node: N3.to_string(),
                error: "no label".to_string(),
            }
        );

        let err = Tree::default()
            .add(N3, u2("N3", None))
            .add("chassis[0]/bay[4]", u2("N3", None))
            .assemble()
            .unwrap_err();
        assert_eq!(
            err,
            BayIdentError::DuplicateLocation {
                node: "chassis[0]/bay[4]".to_string(),
                location: DiskLocation::new("N3"),
            }
        );

        let key = "chassis[0]/systemboard[0]/slot[0]";
        let err = Tree::default()
            .add(N3, u2("N3", None))
            .add(key, slot("M.2 East", Err("bad".to_string())))
            .assemble()
            .unwrap_err();
        assert_eq!(
            err,
            BayIdentError::SlotType {
                node: key.to_string(),
                error: "bad".to_string(),
            }
        );
    }

    #[test]
    fn children_attach_regardless_of_order() {
        let in_walk_order = Tree::default()
            .add(N3, nvme_bay())
            .add(N3_NVME, nvme(4))
            .add(N3_DISK, disk("S1"))
            .add("chassis[0]/bay[4]", u2("N4", None));
        let mut reordered = Tree::default();
        reordered.0 = in_walk_order.0.iter().rev().cloned().collect();

        let mut expected = in_walk_order.assemble().unwrap();
        expected.reverse();
        assert_eq!(reordered.assemble().unwrap(), expected);
    }
}
