//! The two slots of a node (§27, Layout).

use anyhow::Context;
use std::fs::File;
use std::path::Path;

use super::{SlotPaths, disk};

const STORE_TYPE: &str = "8484680c-9521-48c6-9c11-b0720656f69e";
const VERITY_TYPE: &str = "77ff5f63-e7b6-4633-acf4-1565b864c0e6";

/// The numbers of a slot's partitions, and their devices.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Slot {
    store: (u32, String),
    verity: (u32, String),
}

impl Slot {
    pub(super) fn paths(&self) -> SlotPaths {
        let device = |(_, name): &(u32, String)| Path::new("/dev").join(name);
        SlotPaths {
            store: device(&self.store),
            verity: device(&self.verity),
        }
    }
}

pub(super) struct Slots {
    /// The disk the system runs from, as in `/dev`.
    pub(super) disk: String,
    pub(super) inactive: Slot,
}

impl Slots {
    pub(super) fn find() -> anyhow::Result<Self> {
        let used = disk::below("/dev/mapper/usr".as_ref())?;
        let first = used.first().context("The system is on no partition")?;
        let disk = disk::disk_of(first)?;
        let table = gpt::GptConfig::new()
            .writable(false)
            .open(Path::new("/dev").join(&disk))?;
        let of_type = |kind: &str| -> anyhow::Result<Vec<(u32, String)>> {
            table
                .partitions()
                .iter()
                .filter(|(_, partition)| {
                    let guid = partition.part_type_guid.guid.to_string();
                    guid.eq_ignore_ascii_case(kind)
                })
                .map(|(number, _)| Ok((*number, disk::numbered(&disk, *number)?)))
                .collect()
        };
        let inactive = inactive(of_type(STORE_TYPE)?, of_type(VERITY_TYPE)?, &used)?;
        Ok(Self { disk, inactive })
    }

    /// Gives the inactive slot the partition UUIDs of the version it now
    /// holds. The kernel keeps the old ones until the restart, which does no
    /// harm (S5).
    pub(super) fn rename_inactive(&self, store: &str, verity: &str) -> anyhow::Result<()> {
        let mut table = gpt::GptConfig::new()
            .writable(true)
            .open(Path::new("/dev").join(&self.disk))?;
        let mut partitions = table.partitions().clone();
        for (number, uuid, label) in [
            (self.inactive.store.0, store, "store"),
            (self.inactive.verity.0, verity, "store-verity"),
        ] {
            let partition = partitions
                .get_mut(&number)
                .context("The slot is not in the partition table")?;
            partition.part_guid = uuid.parse()?;
            partition.name = label.into();
        }
        table.update_partitions(partitions)?;
        let device: File = table.write()?;
        device.sync_all()?;
        Ok(())
    }
}

/// The slot none of whose partitions is in `used`. The slots are the first
/// and the second partition of each type, in the order of the table.
fn inactive(
    stores: Vec<(u32, String)>,
    verities: Vec<(u32, String)>,
    used: &[String],
) -> anyhow::Result<Slot> {
    anyhow::ensure!(
        stores.len() == 2 && verities.len() == 2,
        "The disk does not have two slots"
    );
    let in_use = |partition: &(u32, String)| used.contains(&partition.1);
    let mut free = stores
        .into_iter()
        .zip(verities)
        .filter(|(store, verity)| !in_use(store) && !in_use(verity));
    match (free.next(), free.next()) {
        (Some((store, verity)), None) => Ok(Slot { store, verity }),
        _ => anyhow::bail!("Could not tell which slot is in use"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn never_picks_the_slot_in_use() {
        let part = |number: u32| (number, format!("vda{number}"));
        let stores = || vec![part(4), part(6)];
        let verities = || vec![part(3), part(5)];
        let used = |numbers: [u32; 2]| numbers.map(|n| format!("vda{n}")).to_vec();

        let slot = inactive(stores(), verities(), &used([3, 4])).unwrap();
        assert_eq!((slot.store.0, slot.verity.0), (6, 5));
        let slot = inactive(stores(), verities(), &used([6, 5])).unwrap();
        assert_eq!((slot.store.0, slot.verity.0), (4, 3));

        // Half of each: something is wrong, so nothing is written.
        assert!(inactive(stores(), verities(), &used([4, 5])).is_err());
        assert!(inactive(stores(), verities(), &[]).is_err());
        assert!(inactive(vec![part(4)], vec![part(3)], &used([1, 2])).is_err());
    }
}
