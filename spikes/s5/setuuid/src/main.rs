//! `setuuid DISK (PARTITION UUID)...`: sets partition UUIDs on a disk in use.
//! Only the partition table is written; the running kernel keeps its view.

use std::error::Error;

fn main() -> Result<(), Box<dyn Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut table = gpt::GptConfig::new().writable(true).open(&args[0])?;
    let mut partitions = table.partitions().clone();
    for pair in args[1..].chunks(2) {
        let number: u32 = pair[0].parse()?;
        let partition = partitions.get_mut(&number).ok_or("no such partition")?;
        partition.part_guid = uuid::Uuid::parse_str(&pair[1])?;
    }
    table.update_partitions(partitions)?;
    table.write()?.sync_all()?;
    Ok(())
}
