// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Builds the list of disk bays from the nodes of the hardware topology.
//!
//! On Oxide boards, the U.2 bays are `bay` nodes under the chassis, and the
//! M.2 sockets are `slot` nodes under the system board whose slot type is
//! M.2. Other slots, such as CEM slots, are not disk bays. Instance numbers
//! differ between boards: for example, the M.2 sockets are `slot=26` and
//! `slot=27` on Gimlet, but `slot=22` and `slot=23` on Cosmo. Therefore, we
//! recognize a bay by its node name and slot type, and we name it by its
//! label.
//!
//! The `oxhc` enumerator in illumos fills in each bay from the device behind
//! the bay's PCIe bridge (see `topo_oxhc_enum_pcie_child` in illumos):
//!
//! - If there is no device, the bay node has no children.
//! - If the device is bound to the `nvme` driver, oxhc sets the bay's
//!   `binding/driver` property to `nvme`. If the disk enumerator then
//!   succeeds, the bay node has an `nvme` child. The `nvme` node has one
//!   `disk` child for each namespace considered usable by the nvme driver.
//! - If any other device is present, oxhc adds a `board` child with an `ic`
//!   child of its own, as a placeholder for the device. The `ic` node
//!   records the device's driver, if it has one, and its devfs path. oxhc
//!   does not set `binding/driver` in this case.
//!
//! On illumos, the topology is read into [`TopoNode`]s elsewhere in this
//! crate. This module only works with those values. Therefore, its tests can
//! run on any platform.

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
// libtopo is only available on illumos. On other platforms, we define a
// stand-in value so that the tests in this module can classify slots.
#[cfg(not(target_os = "illumos"))]
const TOPO_SLOT_TYPE_M2: u32 = 3;

/// An error that prevents us from identifying one of the bays in the
/// topology.
///
/// An error of this kind fails the whole read, rather than leaving out only
/// the bay that could not be identified. If we left that bay out of a
/// successful read, callers could not tell it apart from a bay that the
/// topology no longer has.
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

/// Returns every disk bay among `nodes`, with what the topology found in
/// each bay.
///
/// The bays are returned in the same order as `nodes`. A node belongs to a
/// bay through its parent: an `nvme` or `board` node directly under the bay,
/// a `disk` node under that `nvme` node, or an `ic` node under that `board`
/// node. We ignore nodes anywhere else.
///
/// For each node, this function:
///
/// 1. Determines whether the node is a disk bay, and of which kind.
/// 2. Identifies the bay by its label.
/// 3. Reads the bay's PCIe slot and binding driver from the bay node.
/// 4. Looks for the bay's occupant among the bay node's children.
/// 5. Checks whether oxhc found an NVMe device in the bay but did not
///    enumerate it.
///
/// If the topology only partly describes a bay, or if any of the bay's nodes
/// could not be read, the bay is still returned, with a [`BayProblem`] in
/// [`ObservedBay::contents`]. If a bay has more than one problem, we record
/// the first one we find. In steps 3 and 4, we check for problems in a fixed
/// order: the PCIe slot, then the binding driver, then each of the bay's
/// children in the order of `nodes`. We check the children of an `nvme` or
/// `board` node immediately after that node. The tests `bay_binding_problems`
/// and `first_problem_in_walk_order_wins` check this order.
///
/// # Errors
///
/// Returns a [`BayIdentError`] if a `slot` node's slot type could not be
/// read, or if a bay's label could not be read, is empty, or is the same as
/// the label of an earlier bay.
pub(crate) fn assemble_bays(
    log: &Logger,
    nodes: &[TopoNode],
) -> Result<Vec<ObservedBay>, BayIdentError> {
    // Index the nodes by their parent's key, so that we can look up the
    // children of a bay, and the children of its `nvme` and `board` nodes.
    // Each list of children is in the same order as `nodes`.
    let mut children: HashMap<&NodeKey, Vec<&TopoNode>> = HashMap::new();
    for node in nodes {
        if let Some(parent) = &node.parent {
            children.entry(parent).or_default().push(node);
        }
    }
    let children_of =
        |key: &NodeKey| children.get(key).map(Vec::as_slice).unwrap_or(&[]);

    let mut bays: Vec<ObservedBay> = Vec::new();
    for node in nodes {
        // 1. Determine whether this node is a disk bay, and of which kind.
        let (kind, props): (DiskVariant, &BayProps) = match &node.kind {
            TopoNodeKind::Bay(props) => (DiskVariant::U2, props),
            TopoNodeKind::Slot {
                slot_type: Ok(Some(TOPO_SLOT_TYPE_M2)),
                props,
            } => (DiskVariant::M2, props),
            TopoNodeKind::Slot { slot_type: Err(error), .. } => {
                return Err(BayIdentError::SlotType {
                    node: node.key.to_string(),
                    error: error.clone(),
                });
            }
            // Any other node is not a disk bay. This includes slots with no
            // slot type, and slots of any other type, such as CEM slots.
            _ => continue,
        };

        // 2. Identify the bay by its label, which must be readable,
        // non-empty, and unique.
        let label = match &props.label {
            Ok(label) => label,
            Err(error) => {
                return Err(BayIdentError::UnreadableLabel {
                    node: node.key.to_string(),
                    error: error.clone(),
                });
            }
        };
        if label.is_empty() {
            return Err(BayIdentError::EmptyLabel {
                node: node.key.to_string(),
            });
        }
        let location = DiskLocation::new(label.clone());
        if bays.iter().any(|bay| bay.location == location) {
            return Err(BayIdentError::DuplicateLocation {
                node: node.key.to_string(),
                location,
            });
        }

        // 3. Read the bay's PCIe slot and binding driver. If the topology
        // has no PCIe slot for the bay, or if either property could not be
        // read, the bay is unreadable. We check the PCIe slot first.
        // Therefore, if both properties have problems, we record the PCIe
        // slot's problem.
        let contents = match &props.binding_slot {
            Ok(Some(slot)) => Ok(BayContents {
                pcie_slot: i64::from(*slot),
                occupant: ObservedOccupant::Empty,
            }),
            Ok(None) => Err(BayProblem::NoPcieSlot),
            Err(error) => Err(BayProblem::topology(&node.key, error)),
        };
        let mut bay =
            ObservedBay { location, kind, binding_driver: None, contents };
        // If `binding/driver` could not be read, `bay.binding_driver` stays
        // `None`.
        match &props.binding_driver {
            Ok(binding_driver) => {
                bay.binding_driver = binding_driver.clone();
            }
            Err(error) => {
                bay.record_problem(BayProblem::topology(&node.key, error));
            }
        }

        // 4. Look for the bay's occupant among the bay node's children. We
        // expect at most one `nvme` or `board` child. If there are more,
        // `record_occupant` records `BayProblem::MultipleOccupants`.
        for child in children_of(&node.key) {
            match &child.kind {
                // An NVMe controller. Its `disk` children are its
                // namespaces.
                TopoNodeKind::Nvme { instance, driver, devfs_path } => {
                    // If we cannot record the controller, we skip its
                    // namespaces, because there is no occupant to add them
                    // to.
                    let driver = match driver {
                        Ok(driver) => driver.clone(),
                        Err(error) => {
                            bay.record_problem(BayProblem::topology(
                                &child.key, error,
                            ));
                            continue;
                        }
                    };
                    let devfs_path = match devfs_path {
                        Ok(devfs_path) => devfs_path.clone(),
                        Err(error) => {
                            bay.record_problem(BayProblem::topology(
                                &child.key, error,
                            ));
                            continue;
                        }
                    };
                    let Some(instance) =
                        nvme_instance(log, &child.key, instance)
                    else {
                        bay.record_problem(BayProblem::NvmeWithoutInstance);
                        continue;
                    };
                    bay.record_occupant(ObservedOccupant::Nvme {
                        instance,
                        driver,
                        devfs_path,
                        namespaces: Vec::new(),
                    });

                    for disk in children_of(&child.key) {
                        // Any other kind of child does not describe a
                        // namespace, so we ignore it.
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
                        let namespace = ObservedNamespace::from_topo(
                            &disk.key,
                            manufacturer,
                            model,
                            serial,
                            devfs_path,
                            logical_disk,
                        );
                        match namespace {
                            Ok(namespace) => bay.record_namespace(namespace),
                            Err(problem) => bay.record_problem(problem),
                        }
                    }
                }

                // oxhc's placeholder for a device that the topology does not
                // enumerate. We record the occupant now. Then, we fill in the
                // device's driver and devfs path from the `ic` node under
                // the `board` node, if there is one.
                TopoNodeKind::Board => {
                    bay.record_occupant(ObservedOccupant::Other {
                        driver: None,
                        devfs_path: None,
                    });
                    for ic in children_of(&child.key) {
                        // Any other kind of child does not describe the
                        // device, so we ignore it.
                        let TopoNodeKind::Ic { driver, devfs_path } = &ic.kind
                        else {
                            continue;
                        };
                        let driver = match driver {
                            Ok(driver) => driver.clone(),
                            Err(error) => {
                                bay.record_problem(BayProblem::topology(
                                    &ic.key, error,
                                ));
                                continue;
                            }
                        };
                        let devfs_path = match devfs_path {
                            Ok(devfs_path) => devfs_path.clone(),
                            Err(error) => {
                                bay.record_problem(BayProblem::topology(
                                    &ic.key, error,
                                ));
                                continue;
                            }
                        };
                        bay.record_placeholder_device(driver, devfs_path);
                    }
                }

                // Any other kind of child is not an occupant of the bay, so
                // we ignore it.
                _ => {}
            }
        }

        // 5. If oxhc found a device bound to the nvme driver, but the bay has
        // no occupant, then the disk enumerator did not enumerate the
        // device. See `BayProblem::NvmeNotEnumerated`.
        let is_empty = matches!(
            &bay.contents,
            Ok(BayContents { occupant: ObservedOccupant::Empty, .. })
        );
        if is_empty && bay.binding_driver.as_deref() == Some("nvme") {
            bay.record_problem(BayProblem::NvmeNotEnumerated);
        }

        bays.push(bay);
    }
    Ok(bays)
}

/// Returns the driver instance of an `nvme` node, from its `io/instance`
/// property.
///
/// If the node has no such property, if the property could not be read, or
/// if [`NvmeInstance::from_topo`] rejects its value, this function logs a
/// message and returns `None`.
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

// These methods fill in an `ObservedBay` as `assemble_bays` walks the
// topology. They are only used by `assemble_bays`, so they are defined here
// rather than with the type in `disk_bay.rs`.
//
// Once a problem has been recorded for a bay, these methods do not change
// the bay's contents again. Therefore, the first problem found is the one
// that is reported.
impl ObservedBay {
    /// Records a problem that prevents the topology from describing this
    /// bay.
    ///
    /// If a problem has already been recorded, this keeps the earlier
    /// problem.
    fn record_problem(&mut self, problem: BayProblem) {
        if self.contents.is_ok() {
            self.contents = Err(problem);
        }
    }

    /// Records the device that occupies this bay.
    ///
    /// If an occupant has already been recorded, the topology reports more
    /// than one device in this bay. In that case, this records
    /// [`BayProblem::MultipleOccupants`] instead. If a problem has already
    /// been recorded, this does nothing.
    fn record_occupant(&mut self, occupant: ObservedOccupant) {
        let Ok(contents) = &mut self.contents else {
            return;
        };
        if contents.occupant == ObservedOccupant::Empty {
            contents.occupant = occupant;
        } else {
            self.contents = Err(BayProblem::MultipleOccupants);
        }
    }

    /// Adds a namespace to the NVMe controller that occupies this bay.
    ///
    /// If a problem has been recorded for this bay, or if its occupant is
    /// not an NVMe controller, this does nothing. `assemble_bays` only calls
    /// this method after recording an NVMe controller as the occupant.
    /// Therefore, if no problem has been recorded, the occupant is that
    /// controller.
    fn record_namespace(&mut self, namespace: ObservedNamespace) {
        if let Ok(BayContents {
            occupant: ObservedOccupant::Nvme { namespaces, .. },
            ..
        }) = &mut self.contents
        {
            namespaces.push(namespace);
        }
    }

    /// Records the driver and devfs path of the device represented by this
    /// bay's placeholder `board` node.
    ///
    /// This replaces any driver and devfs path recorded earlier. If a problem
    /// has been recorded for this bay, or if its occupant is not a
    /// placeholder, this does nothing. `assemble_bays` only calls this method
    /// after recording a placeholder as the occupant. Therefore, if no
    /// problem has been recorded, the occupant is that placeholder.
    fn record_placeholder_device(
        &mut self,
        driver: Option<String>,
        devfs_path: Option<String>,
    ) {
        if let Ok(BayContents {
            occupant:
                ObservedOccupant::Other {
                    driver: recorded_driver,
                    devfs_path: recorded_devfs_path,
                },
            ..
        }) = &mut self.contents
        {
            *recorded_driver = driver;
            *recorded_devfs_path = devfs_path;
        }
    }
}

// This constructor is only used by `assemble_bays`, so it is defined here
// rather than with the type in `disk_bay.rs`.
impl ObservedNamespace {
    /// Builds a namespace from the properties of the topology's `disk` node
    /// `node`.
    ///
    /// Every property except `storage/logical-disk` is required.
    ///
    /// If any property could not be read, this returns
    /// [`BayProblem::Topology`] with the error for the first such property.
    /// Otherwise, if a required property is missing, this returns
    /// [`BayProblem::IncompleteDisk`], naming the first missing property.
    fn from_topo(
        node: &NodeKey,
        manufacturer: &Prop<String>,
        model: &Prop<String>,
        serial: &Prop<String>,
        devfs_path: &Prop<String>,
        logical_disk: &Prop<String>,
    ) -> Result<Self, BayProblem> {
        // Check every property for read errors before checking for missing
        // properties. Therefore, an unreadable property is reported even if
        // a property before it is missing.
        for property in [manufacturer, model, serial, devfs_path, logical_disk]
        {
            if let Err(error) = property {
                return Err(BayProblem::topology(node, error));
            }
        }

        let manufacturer =
            required_disk_property(node, "storage/manufacturer", manufacturer)?;
        let model = required_disk_property(node, "storage/model", model)?;
        let serial =
            required_disk_property(node, "storage/serial-number", serial)?;
        let devfs_path =
            required_disk_property(node, "io/devfs-path", devfs_path)?;
        // `storage/logical-disk` is optional. The loop above has already
        // returned if it could not be read.
        let logical_disk = logical_disk.clone().ok().flatten();

        Ok(ObservedNamespace {
            manufacturer,
            model,
            serial,
            devfs_path,
            logical_disk,
        })
    }
}

/// Returns the value of the required property `name` of the topology's
/// `disk` node `node`.
///
/// If the property could not be read, this returns [`BayProblem::Topology`].
/// If the node does not have the property, this returns
/// [`BayProblem::IncompleteDisk`], naming the property.
fn required_disk_property(
    node: &NodeKey,
    name: &str,
    value: &Prop<String>,
) -> Result<String, BayProblem> {
    match value {
        Ok(Some(value)) => Ok(value.clone()),
        Ok(None) => Err(BayProblem::IncompleteDisk {
            node: node.to_string(),
            property: name.to_string(),
        }),
        Err(error) => Err(BayProblem::topology(node, error)),
    }
}

// This constructor is only used by `assemble_bays`, so it is defined here
// rather than with the type in `disk_bay.rs`.
impl BayProblem {
    /// Returns a [`BayProblem::Topology`] for a property of the topology node
    /// `node` that could not be read, with libtopo's error message.
    fn topology(node: &NodeKey, error: &str) -> Self {
        BayProblem::Topology {
            node: node.to_string(),
            error: error.to_string(),
        }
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
