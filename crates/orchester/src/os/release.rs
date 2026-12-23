//! Installing a release on one node by hand, and signing one (D19.7).

use anyhow::Context;
use clap::Args;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use helper::release::{MANIFEST_NAME, OsFile, OsManifest, SignedManifest};
use helper::{HelperRequest, HelperResponse};

#[derive(Args, Debug)]
pub struct UpdateArgs {
    #[arg(
        long,
        required = true,
        help = "Update this machine, without the cluster"
    )]
    local: bool,
    #[arg(long, value_name = "FILE", help = "The signed release manifest")]
    manifest: PathBuf,
    #[arg(long, value_name = "DIR", help = "The directory with its files")]
    dir: PathBuf,
}

/// Installs a release and restarts into it.
pub async fn update(args: &UpdateArgs) -> anyhow::Result<()> {
    let manifest = std::fs::read(&args.manifest)
        .with_context(|| format!("Failed to read {}", args.manifest.display()))?;
    // The helper has another working directory.
    let dir = args.dir.canonicalize()?;
    let dir = dir.to_str().context("The directory's name is not UTF-8")?;
    ask(HelperRequest::InstallSystem {
        manifest,
        dir: dir.to_owned(),
    })
    .await?;
    println!("Installed. This machine restarts now");
    ask(HelperRequest::RestartSystem).await
}

async fn ask(request: HelperRequest) -> anyhow::Result<()> {
    match helper::request(Path::new(helper::SOCKET), &request).await? {
        HelperResponse::Done => Ok(()),
        HelperResponse::Error { message } => Err(anyhow::Error::msg(message)),
        other => anyhow::bail!("Unexpected answer of the helper: {other:?}"),
    }
}

#[derive(Args, Debug)]
pub struct SignArgs {
    #[arg(long, value_name = "FILE", help = "The release key, not encrypted")]
    key: PathBuf,
    #[arg(long)]
    version: semver::Version,
    #[arg(long, default_value = daemon::TARGET)]
    target: String,
    #[arg(long, help = "The release closes a serious hole and must not wait")]
    security: bool,
    #[arg(
        long,
        value_name = "DIR",
        help = "The files of the release: `store`, `store-verity`, `uki.efi` and `roothash`"
    )]
    parts: PathBuf,
    #[arg(long, value_name = "FILE", help = "The disk image")]
    image: PathBuf,
    #[arg(long, value_name = "FILE", default_value = MANIFEST_NAME)]
    out: PathBuf,
}

/// Writes the signed manifest of a release.
pub fn sign(args: &SignArgs) -> anyhow::Result<()> {
    let key = ssh_key::PrivateKey::read_openssh_file(&args.key)
        .with_context(|| format!("Failed to read the key {}", args.key.display()))?;
    let describe = |path: &Path| -> anyhow::Result<OsFile> {
        let name = path.file_name().and_then(|name| name.to_str());
        let file =
            File::open(path).with_context(|| format!("Failed to open {}", path.display()))?;
        OsFile::describe(name.context("The file has no name")?, file)
    };
    let part = |name: &str| describe(&args.parts.join(name));
    let root_hash = std::fs::read_to_string(args.parts.join("roothash"))?;
    let root_hash = data_encoding::HEXLOWER.decode(root_hash.trim().as_bytes())?;
    let manifest = OsManifest {
        version: args.version.to_string(),
        target: args.target.clone(),
        released_at: SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs(),
        security: args.security,
        image: describe(&args.image)?,
        store: part("store")?,
        verity: part("store-verity")?,
        uki: part("uki.efi")?,
        roothash: root_hash
            .try_into()
            .map_err(|_| anyhow::anyhow!("The root hash does not have 32 bytes"))?,
    };
    let signed = SignedManifest::sign(&manifest, &key)?;
    std::fs::write(&args.out, signed.to_bytes()?)
        .with_context(|| format!("Failed to write {}", args.out.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_signed_release_names_its_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| dir.path().join(name);
        for name in ["store", "store-verity", "uki.efi", "image.raw"] {
            std::fs::write(path(name), name).unwrap();
        }
        std::fs::write(path("roothash"), format!("{}\n", "07".repeat(32))).unwrap();
        let keypair = ssh_key::private::Ed25519Keypair::from_seed(&[5; 32]);
        let key = ssh_key::PrivateKey::from(keypair);
        key.write_openssh_file(&path("key"), ssh_key::LineEnding::LF)
            .unwrap();

        sign(&SignArgs {
            key: path("key"),
            version: "1.2.3".parse().unwrap(),
            target: "t".into(),
            security: true,
            parts: dir.path().into(),
            image: path("image.raw"),
            out: path("os-manifest"),
        })
        .unwrap();

        let signed = std::fs::read(path("os-manifest")).unwrap();
        let signed = SignedManifest::from_bytes(&signed).unwrap();
        let manifest = signed.verify(key.public_key()).unwrap();
        assert_eq!(manifest.version, "1.2.3");
        assert!(manifest.security);
        assert_eq!(manifest.roothash, [7; 32]);
        assert_eq!(manifest.image.name, "image.raw");
        manifest.store.check(&b"store"[..]).unwrap();
        manifest.verity.check(&b"store-verity"[..]).unwrap();
        manifest.uki.check(&b"uki.efi"[..]).unwrap();
    }
}
