//! `orchester image`: writes the node image orchester-os for one machine
//! (orchester.md §27, D19.5).

mod device;
pub(crate) mod seed;

use anyhow::Context;
use clap::{Args, Subcommand};
use daemon::enroll::{self, EnrolClaims, Seed, StaticNetwork};
use daemon::releases::{self, Source};
use helper::release::{OsFile, OsManifest, SignedManifest, release_key};
use orchester_config::AppConfig;
use std::fs::File;
use std::io::{IsTerminal, Seek, Write};
use std::net::IpAddr;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::join::Peer;
use crate::remote::TargetArgs;
use crate::root_key::{self, RootKeyArgs};
use crate::token;

#[derive(Subcommand, Debug)]
pub enum ImageCommand {
    /// write the node image for one new machine to a stick, a disk or a file.
    Write {
        #[command(flatten)]
        args: Box<WriteArgs>,
    },
}

#[derive(Args, Debug)]
pub struct WriteArgs {
    #[arg(
        required_unless_present = "out",
        help = "The stick or disk to write to, e.g. /dev/sdX (Linux only, needs root). Everything on it is lost"
    )]
    device: Option<PathBuf>,
    #[arg(
        long,
        value_name = "FILE",
        conflicts_with = "device",
        help = "Write a new file instead of a device"
    )]
    out: Option<PathBuf>,
    #[arg(long, value_parser = parse_name, help = "The host name of the machine")]
    name: String,
    #[arg(
        long,
        default_value = "24h",
        value_parser = token::parse_validity,
        help = "How long the machine may ask to join, e.g. 2h or 3d, at most 7d"
    )]
    expires: Duration,
    #[arg(
        long = "peer",
        value_name = "NODE_ID@HOST:PORT",
        help = "A node of the cluster the machine asks, as the machine reaches it; repeat to try several [default: the nodes in the cluster file]"
    )]
    peers: Vec<Peer>,
    #[arg(
        long,
        value_name = "ADDRESS/PREFIX",
        requires = "gateway",
        help = "The machine's address, e.g. 192.0.2.10/24 [default: from DHCP]"
    )]
    ip: Option<ipnet::IpNet>,
    #[arg(long, requires = "ip", help = "The machine's default gateway")]
    gateway: Option<IpAddr>,
    #[arg(long, requires = "ip", help = "A DNS server; repeat for several")]
    dns: Vec<IpAddr>,
    #[arg(
        long,
        value_name = "ID",
        help = "The disk of the machine to install to, as named in /dev/disk/by-id. Everything on it is lost [default: its only empty disk]"
    )]
    disk: Option<String>,
    #[arg(long, help = "Do not install on a machine without a TPM")]
    require_tpm: bool,
    #[arg(long, help = "Do not install on a machine without Secure Boot")]
    require_secure_boot: bool,
    #[arg(
        long,
        value_name = "FILE",
        requires = "manifest",
        conflicts_with = "source",
        help = "The image to write, instead of fetching it"
    )]
    image: Option<PathBuf>,
    #[arg(
        long,
        value_name = "FILE",
        requires = "image",
        help = "The signed release manifest that names the image"
    )]
    manifest: Option<PathBuf>,
    #[arg(
        long,
        value_name = "URL",
        default_value = releases::DEFAULT_SOURCE,
        help = "Where to fetch the release from"
    )]
    source: String,
    // For tests: what the image would hold, without an image.
    #[arg(long, hide = true, requires = "out")]
    seed_only: bool,
    #[arg(long, help = "Overwrite the device without asking")]
    yes: bool,
    #[arg(
        long,
        help = "Wait until the machine started from the image, and approve it"
    )]
    wait: bool,
    #[command(flatten)]
    target: TargetArgs,
    #[command(flatten)]
    root_key: RootKeyArgs,
}

fn parse_name(text: &str) -> Result<String, String> {
    enroll::check_name(text).map_err(|e| e.to_string())?;
    Ok(text.to_owned())
}

pub async fn handle(command: &ImageCommand, config: &AppConfig) -> anyhow::Result<()> {
    match command {
        ImageCommand::Write { args } => write(args, config).await,
    }
}

async fn write(args: &WriteArgs, config: &AppConfig) -> anyhow::Result<()> {
    // The slow and the final steps come last, after everything that may
    // still fail.
    let device = args
        .device
        .as_deref()
        .map(device::Device::find)
        .transpose()?;
    if let Some(device) = &device
        && !args.yes
    {
        confirm(device)?;
    }
    let (seed, claims) = new_seed(args, config)?;

    if let (true, Some(out)) = (args.seed_only, &args.out) {
        create(out)?.write_all(seed.render()?.as_bytes())?;
        return Ok(());
    }

    let (manifest, mut image) = match (&args.image, &args.manifest) {
        (Some(image), Some(manifest)) => {
            let signed = SignedManifest::from_bytes(&std::fs::read(manifest)?)?;
            let image =
                File::open(image).with_context(|| format!("Failed to open {}", image.display()))?;
            (signed.verify(&release_key())?, image)
        }
        _ => fetch(&args.source, config).await?,
    };
    check_image(&manifest, &mut image)?;

    let (mut target, name) = match (&device, &args.out) {
        (Some(device), _) => {
            device.check_size(manifest.image.size)?;
            (device.open()?, device.path().display().to_string())
        }
        (None, Some(out)) => (create(out)?, out.display().to_string()),
        (None, None) => unreachable!("clap requires a device or --out"),
    };
    eprintln!("Writing orchester-os {} to {name}", manifest.version);
    std::io::copy(&mut image, &mut target).with_context(|| format!("Failed to write {name}"))?;
    seed::write(&mut target, &seed)?;
    target
        .sync_all()
        .with_context(|| format!("Failed to write {name}"))?;

    if !args.wait {
        println!(
            "Wrote the image for {}. Start the machine from it, then approve it with `orchester node approve {}`.",
            args.name, args.name
        );
        return Ok(());
    }
    println!(
        "Wrote the image for {}. Start the machine from it; waiting for it to ask.",
        args.name
    );
    drop(target);
    let enrol_key = iroh::PublicKey::from_bytes(&claims.enrol_key)?;
    crate::approve::approve_image(
        enrol_key,
        claims.expires_at,
        &args.target,
        &args.root_key,
        config,
    )
    .await
}

/// The seed for a new machine, with an enrolment key made for it alone.
fn new_seed(args: &WriteArgs, config: &AppConfig) -> anyhow::Result<(Seed, EnrolClaims)> {
    let (known, cluster_id) = token::known_cluster(config)?;
    let peers = if args.peers.is_empty() {
        known
            .nodes
            .iter()
            .map(Peer::try_from)
            .collect::<anyhow::Result<Vec<_>>>()?
    } else {
        args.peers.clone()
    };
    anyhow::ensure!(
        !peers.is_empty(),
        "No nodes are known in the cluster file. Pass one with --peer."
    );

    let signer = args.root_key.resolve(config)?;
    let enrol = iroh::SecretKey::generate();
    let claims = EnrolClaims::new(cluster_id, enrol.public(), &args.name, args.expires);
    let statement = root_key::sign_statement(&signer, &claims)?;
    let root = args.root_key.cluster_root(&signer)?;
    let seed = Seed {
        cluster_id: cluster_id.to_string(),
        root_key: root.to_openssh()?,
        name: args.name.clone(),
        peers,
        enrol_secret: Seed::encode_secret(&enrol),
        statement: enroll::encode_statement(&statement)?,
        disk: args.disk.clone(),
        require_tpm: args.require_tpm,
        require_secure_boot: args.require_secure_boot,
        network: args
            .ip
            .zip(args.gateway)
            .map(|(address, gateway)| StaticNetwork {
                address,
                gateway,
                dns: args.dns.clone(),
            }),
    };
    Ok((seed, claims))
}

fn confirm(device: &device::Device) -> anyhow::Result<()> {
    anyhow::ensure!(
        std::io::stdin().is_terminal(),
        "Pass --yes to overwrite {device} without being asked"
    );
    let overwrite = inquire::Confirm::new(&format!("Overwrite everything on {device}?"))
        .with_default(false)
        .prompt()?;
    anyhow::ensure!(overwrite, "Nothing was written");
    Ok(())
}

/// Fetches the release at `source` into a file that is gone once it is
/// closed.
async fn fetch(source: &str, config: &AppConfig) -> anyhow::Result<(OsManifest, File)> {
    let source = Source::new(source)?;
    let (_, manifest) = source.manifest().await?;
    eprintln!(
        "Fetching orchester-os {} ({} MiB)",
        manifest.version,
        manifest.image.size >> 20
    );
    std::fs::create_dir_all(&config.client_dir)?;
    let path = Path::new(&config.client_dir).join(format!("os-image.{}", std::process::id()));
    let mut file = create(&path)?;
    std::fs::remove_file(&path)?;
    // It is published compressed, but the manifest describes what is written.
    let packed = OsFile {
        name: format!("{}.zst", manifest.image.name),
        ..manifest.image.clone()
    };
    let mut unpacker = unpacker(&file, manifest.image.size)?;
    source.file(&packed, &mut unpacker).await?;
    unpacker.flush()?;
    file.rewind()?;
    Ok((manifest, file))
}

/// Unpacks what is written to it into `target`, at most `size` bytes: nothing
/// has checked the download yet.
fn unpacker<W: Write>(
    target: W,
    size: u64,
) -> std::io::Result<zstd::stream::write::Decoder<'static, AtMost<W>>> {
    zstd::stream::write::Decoder::new(AtMost { target, left: size })
}

/// Refuses to write more than `left` bytes.
struct AtMost<W> {
    target: W,
    left: u64,
}

impl<W: Write> Write for AtMost<W> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if bytes.len() as u64 > self.left {
            return Err(std::io::Error::other(
                "The image is larger than it should be",
            ));
        }
        let written = self.target.write(bytes)?;
        self.left -= written as u64;
        Ok(written)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.target.flush()
    }
}

/// Fails unless `image` is the one in the manifest; leaves it at its start.
fn check_image(manifest: &OsManifest, image: &mut File) -> anyhow::Result<()> {
    manifest.image.check(&mut *image)?;
    image.rewind()?;
    Ok(())
}

/// A new file only its owner can read: an image holds an enrolment key.
fn create(path: &Path) -> anyhow::Result<File> {
    File::options()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .with_context(|| format!("Failed to create {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use helper::release::OsFile;

    fn seed() -> Seed {
        Seed {
            cluster_id: "00112233445566778899aabbccddeeff".into(),
            root_key: "ssh-ed25519 AAAA".into(),
            name: "web1".into(),
            peers: vec![],
            enrol_secret: "secret".into(),
            statement: "statement".into(),
            disk: Some("nvme-Disk_1".into()),
            require_tpm: true,
            require_secure_boot: false,
            network: None,
        }
    }

    /// A small disk image with an ESP and a seed partition without a seed.
    fn disk_image(path: &Path) -> File {
        let mut file = create(path).unwrap();
        file.set_len(40 * 1024 * 1024).unwrap();
        let mbr = gpt::mbr::ProtectiveMBR::with_lb_size(40 * 1024 * 2 - 1);
        mbr.overwrite_lba0(&mut file).unwrap();
        let mut table = gpt::GptConfig::new()
            .writable(true)
            .create_from_device(&mut file, None)
            .unwrap();
        table
            .add_partition("esp", 1024 * 1024, gpt::partition_types::EFI, 0, None)
            .unwrap();
        table
            .add_partition(
                "seed",
                16 * 1024 * 1024,
                gpt::partition_types::LINUX_FS,
                0,
                None,
            )
            .unwrap();
        table.write().unwrap();
        // The image build leaves a file system there that cannot be used.
        let (start, _) = self::seed::partition(&mut file).unwrap();
        file.seek(std::io::SeekFrom::Start(start)).unwrap();
        file.write_all(&[0xeb; 4096]).unwrap();
        file
    }

    #[test]
    fn the_seed_can_be_read_back_from_the_image() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("image");
        let mut image = disk_image(&path);
        assert!(self::seed::read(&mut image).unwrap().is_none());

        self::seed::write(&mut image, &seed()).unwrap();
        drop(image);

        let mut image = File::options().read(true).write(true).open(&path).unwrap();
        assert_eq!(self::seed::read(&mut image).unwrap(), Some(seed()));

        // The setup wipes it, and nothing of the file system stays (D19.6).
        self::seed::wipe(&mut image).unwrap();
        assert!(self::seed::read(&mut image).unwrap().is_none());

        // The stick can be used again.
        self::seed::write(&mut image, &seed()).unwrap();
        assert_eq!(self::seed::read(&mut image).unwrap(), Some(seed()));
    }

    #[test]
    fn refuses_an_image_that_does_not_match_its_manifest() {
        let dir = tempfile::tempdir().unwrap();
        let file = |name: &str, content: &[u8]| {
            let mut file = create(&dir.path().join(name)).unwrap();
            file.write_all(content).unwrap();
            file.rewind().unwrap();
            file
        };
        let other = OsFile::describe("other", &b""[..]).unwrap();
        let manifest = OsManifest {
            version: "0.1.0".into(),
            target: "x86_64-unknown-linux-gnu".into(),
            released_at: 1,
            security: false,
            image: OsFile::describe("image", &b"the image"[..]).unwrap(),
            store: other.clone(),
            verity: other.clone(),
            uki: other,
            roothash: [0; 32],
        };

        let mut good = file("good", b"the image");
        check_image(&manifest, &mut good).unwrap();
        // It is then written from its start.
        assert_eq!(good.stream_position().unwrap(), 0);
        assert!(check_image(&manifest, &mut file("bad", b"an image!")).is_err());
        assert!(check_image(&manifest, &mut file("longer", b"the image and more")).is_err());
    }

    #[test]
    fn a_compressed_image_is_unpacked_up_to_its_size() {
        let image = vec![7; 1 << 20];
        let packed = zstd::encode_all(&image[..], 0).unwrap();

        let mut unpacked = Vec::new();
        let mut writer = unpacker(&mut unpacked, image.len() as u64).unwrap();
        writer.write_all(&packed).unwrap();
        writer.flush().unwrap();
        drop(writer);
        assert!(unpacked == image);

        let mut writer = unpacker(Vec::new(), image.len() as u64 - 1).unwrap();
        let written = writer.write_all(&packed).and_then(|()| writer.flush());
        assert!(written.is_err());
    }

    #[test]
    fn an_image_file_is_readable_by_its_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("image");
        create(&path).unwrap();
        assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o600);
        assert!(create(&path).is_err(), "never overwrites a file");
    }
}
