// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Builds the disk bays from the nodes of the hardware topology.
//!
//! On Oxide boards the U.2 bays are `bay` nodes under the chassis and the
//! M.2 sockets are `slot` nodes, with slot type M.2, under the system
//! board. Other slots, such as CEM slots, are not disk bays. Instance
//! numbers differ between boards (the M.2s are `slot=26` and `27` on Gimlet
//! and `slot=22` and `23` on Cosmo), so we recognize bays by node name and
//! slot type, and name them by their labels.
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
//! The illumos module reads the topology into [`TopoNode`]s. This module
//! only works with those copies, so that it can be tested on any platform.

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

/// Why [`assemble_bays`] could not identify a bay, or could not tell whether
/// a slot is one.
///
/// Any of these fails the whole read, not just the one bay: a bay left out
/// of a successful read would look like one the topology no longer has.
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

/// Returns every bay among `nodes`, in order, with what the topology found
/// behind it.
///
/// A node belongs to a bay through its parent: an `nvme` or `board` directly
/// under the bay, a `disk` under that `nvme`, an `ic` under that `board`.
/// Nodes anywhere else are ignored.
///
/// A bay the topology only partly describes, or whose nodes could not be
/// read, comes back with an `Err` in [`ObservedBay::contents`]. If a bay has
/// more than one problem, the first one found is reported. The bay's own
/// properties are checked first, then its children in the order they appear
/// in `nodes`. Each child's own children are checked before the bay's next
/// child.
///
/// # Errors
///
/// Returns a [`BayIdentError`] if a bay's label is empty or can't be read,
/// if two bays have the same label, or if the slot type of a `slot` node
/// can't be read.
pub(crate) fn assemble_bays(
    log: &Logger,
    nodes: &[TopoNode],
) -> Result<Vec<ObservedBay>, BayIdentError> {
    let children = Children::new(nodes);
    let mut bays: Vec<ObservedBay> = Vec::new();
    for node in nodes {
        let (kind, props) = match &node.kind {
            TopoNodeKind::Bay(props) => (DiskVariant::U2, props),
            TopoNodeKind::Slot { slot_type, props } => match slot_type {
                Ok(Some(TOPO_SLOT_TYPE_M2)) => (DiskVariant::M2, props),
                // A slot with no slot type, or a type other than M.2, is not
                // a disk bay.
                Ok(_) => continue,
                Err(error) => {
                    return Err(BayIdentError::SlotType {
                        node: node.key.to_string(),
                        error: error.clone(),
                    });
                }
            },
            _ => continue,
        };
        let location = bay_location(&node.key, &props.label, &bays)?;
        let binding_driver = match &props.binding_driver {
            Ok(driver) => driver.clone(),
            // `read_bay_contents` reports the error as the bay's problem.
            Err(_) => None,
        };
        let contents = read_bay_contents(log, &children, node, props);
        bays.push(ObservedBay { location, kind, binding_driver, contents });
    }
    Ok(bays)
}

/// The children of each node in a topology snapshot, in the order they
/// appear in the snapshot.
struct Children<'a>(HashMap<&'a NodeKey, Vec<&'a TopoNode>>);

impl<'a> Children<'a> {
    fn new(nodes: &'a [TopoNode]) -> Self {
        let mut children: HashMap<&NodeKey, Vec<&TopoNode>> = HashMap::new();
        for node in nodes {
            if let Some(parent) = &node.parent {
                children.entry(parent).or_default().push(node);
            }
        }
        Self(children)
    }

    fn of(&self, key: &NodeKey) -> &[&'a TopoNode] {
        self.0.get(key).map(Vec::as_slice).unwrap_or(&[])
    }
}

/// Returns the location named by a bay's label, which must be readable, not
/// empty, and different from the location of every bay in `bays`.
fn bay_location(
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

/// Returns what the topology found in a bay, or the first problem found
/// while reading the bay's node and its descendants.
fn read_bay_contents(
    log: &Logger,
    children: &Children<'_>,
    bay: &TopoNode,
    props: &BayProps,
) -> Result<BayContents, BayProblem> {
    // A problem with the PCIe slot number is reported before a problem with
    // the driver.
    let pcie_slot =
        prop_value(bay, &props.binding_slot)?.ok_or(BayProblem::NoPcieSlot)?;
    let binding_driver = prop_value(bay, &props.binding_driver)?;

    let mut occupant = ObservedOccupant::Empty;
    for child in children.of(&bay.key) {
        occupant = match &child.kind {
            TopoNodeKind::Nvme { instance, driver, devfs_path } => {
                // We check the nvme node's own properties, then whether the
                // bay already has an occupant, then the namespaces, and
                // report the first problem found.
                let driver = prop_value(child, driver)?.cloned();
                let devfs_path = prop_value(child, devfs_path)?.cloned();
                let instance = nvme_instance(log, &child.key, instance)
                    .ok_or(BayProblem::NvmeWithoutInstance)?;
                if occupant != ObservedOccupant::Empty {
                    return Err(BayProblem::MultipleOccupants);
                }
                let namespaces = read_namespaces(children, child)?;
                ObservedOccupant::Nvme {
                    instance,
                    driver,
                    devfs_path,
                    namespaces,
                }
            }
            TopoNodeKind::Board => {
                // oxhc's placeholder for a device not bound to `nvme`; see
                // the module docs.
                if occupant != ObservedOccupant::Empty {
                    return Err(BayProblem::MultipleOccupants);
                }
                read_placeholder(children, child)?
            }
            _ => continue,
        };
    }

    // oxhc sets `binding/driver = "nvme"` on the bay before it tries to
    // enumerate the device, so an empty bay with that driver holds an NVMe
    // device that oxhc could not enumerate.
    if occupant == ObservedOccupant::Empty
        && binding_driver.is_some_and(|driver| driver == "nvme")
    {
        return Err(BayProblem::NvmeNotEnumerated);
    }

    Ok(BayContents { pcie_slot: i64::from(*pcie_slot), occupant })
}

/// Returns the driver instance in an `nvme` node's `io/instance` property,
/// or logs why there is no usable one and returns `None`.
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

/// Returns the namespaces described by the `disk` children of an `nvme`
/// node, in order.
fn read_namespaces(
    children: &Children<'_>,
    nvme: &TopoNode,
) -> Result<Vec<ObservedNamespace>, BayProblem> {
    let mut namespaces = Vec::new();
    for disk in children.of(&nvme.key) {
        let TopoNodeKind::Disk {
            manufacturer,
            model,
            serial,
            devfs_path,
            logical_disk,
        } = &disk.kind
        else {
            continue;
        };

        // Check every property for a read error before checking whether any
        // are missing, so that a property that can't be read is reported
        // before one that is missing.
        let manufacturer = prop_value(disk, manufacturer)?;
        let model = prop_value(disk, model)?;
        let serial = prop_value(disk, serial)?;
        let devfs_path = prop_value(disk, devfs_path)?;
        let logical_disk = prop_value(disk, logical_disk)?;

        let required = |value: Option<&String>, property: &str| {
            value.cloned().ok_or_else(|| BayProblem::IncompleteDisk {
                node: disk.key.to_string(),
                property: property.to_string(),
            })
        };
        // Only the logical disk name is optional. The fields are evaluated
        // in the order written, so if several properties are missing, the
        // first of them here is the one reported.
        let namespace = ObservedNamespace {
            manufacturer: required(manufacturer, "storage/manufacturer")?,
            model: required(model, "storage/model")?,
            serial: required(serial, "storage/serial-number")?,
            devfs_path: required(devfs_path, "io/devfs-path")?,
            logical_disk: logical_disk.cloned(),
        };
        namespaces.push(namespace);
    }
    Ok(namespaces)
}

/// Returns the occupant for oxhc's placeholder `board` node, with the driver
/// and devfs path of the `ic` node under it, if there is one.
fn read_placeholder(
    children: &Children<'_>,
    board: &TopoNode,
) -> Result<ObservedOccupant, BayProblem> {
    let mut driver = None;
    let mut devfs_path = None;
    for ic in children.of(&board.key) {
        let TopoNodeKind::Ic { driver: ic_driver, devfs_path: ic_devfs_path } =
            &ic.kind
        else {
            continue;
        };
        // If the board has more than one `ic`, the last one's properties
        // are used.
        driver = prop_value(ic, ic_driver)?.cloned();
        devfs_path = prop_value(ic, ic_devfs_path)?.cloned();
    }
    Ok(ObservedOccupant::Other { driver, devfs_path })
}

/// Returns the value of a property of `node`, or `None` if the node does
/// not have it. If libtopo could not read the property, returns a
/// [`BayProblem::Topology`] that names `node`.
fn prop_value<'a, T>(
    node: &TopoNode,
    prop: &'a Prop<T>,
) -> Result<Option<&'a T>, BayProblem> {
    match prop {
        Ok(value) => Ok(value.as_ref()),
        Err(error) => Err(BayProblem::Topology {
            node: node.key.to_string(),
            error: error.clone(),
        }),
    }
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
