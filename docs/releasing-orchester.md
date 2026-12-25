# Releasing orchester

1. Wait until CI passed for the commit on `main`.
2. Push a tag with the version:

   ```bash
   git tag v1.2.0 && git push origin v1.2.0
   ```

`.github/workflows/release.yml` builds the binaries for Linux and macOS and
publishes them with their checksums and a proof of where they were built. The
version is that of the tag. One with a `-`, such as `v1.2.0-rc.1`, is a prerelease,
which `install.sh` only installs when asked for with `--version`.

GitHub shows none of these as the latest release, because nodes that run
orchester-os look for their updates there.
