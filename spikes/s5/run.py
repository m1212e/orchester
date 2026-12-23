#!/usr/bin/env python3
"""Runs one scenario in QEMU (no KVM) and prints what the machine reports.

run.py WORKDIR SCENARIO [--tpm] [--stick IMAGE] [--disk FILE:SIZE]... [--share DIR] [--timeout S]

Firmware variables, TPM state and disks stay in WORKDIR, so a second run is
the same machine at its next start. The paths of the programs come from the
environment: QEMU, SWTPM, OVMF (directory with OVMF_CODE.fd and OVMF_VARS.fd).
"""
import argparse, os, re, shutil, subprocess, sys, time, uuid
from pathlib import Path

parser = argparse.ArgumentParser()
parser.add_argument("work", type=Path)
parser.add_argument("scenario", type=Path)
parser.add_argument("--tpm", action="store_true")
parser.add_argument("--stick", type=Path, help="image to start from, as a USB stick")
parser.add_argument("--disk", action="append", default=[], help="NAME:SIZE or NAME:IMAGE:SIZE")
parser.add_argument("--share", type=Path)
parser.add_argument("--timeout", type=int, default=400)
parser.add_argument("--qemu", action="append", default=[], help="another QEMU argument")
args = parser.parse_args()
work = args.work
work.mkdir(parents=True, exist_ok=True)

variables = work / "vars.fd"
if not variables.exists():
    shutil.copy(Path(os.environ["OVMF"]) / "OVMF_VARS.fd", variables)
    variables.chmod(0o600)


def disk(name, image=None, size=None):
    path = work / f"{name}.raw"
    if not path.exists():
        if image:
            subprocess.run(["cp", "--sparse=always", image, path], check=True)
            path.chmod(0o600)
        else:
            path.touch()
        if size:
            os.truncate(path, int(size) * 2**20)
    return path


command = [
    os.environ["QEMU"], "-M", "q35", "-accel", "tcg,thread=multi", "-cpu", "max", "-smp", "2",
    "-m", "1536", "-nographic", "-nic", "none",
    "-uuid", str(uuid.uuid5(uuid.NAMESPACE_URL, str(work))),
    "-drive", f"if=pflash,format=raw,readonly=on,file={os.environ['OVMF']}/OVMF_CODE.fd",
    "-drive", f"if=pflash,format=raw,file={variables}",
    "-fw_cfg", f"name=opt/io.systemd.credentials/s5.scenario,file={args.scenario}",
]
if args.share:
    command += ["-virtfs", f"local,path={args.share},mount_tag=x,security_model=none,readonly=on,multidevs=remap"]
if args.stick:
    path = disk("stick", args.stick)
    command += ["-device", "qemu-xhci", "-drive", f"if=none,id=stick,format=raw,file={path}",
                "-device", "usb-storage,drive=stick,removable=on"]
for spec in args.disk:
    name, *image, size = spec.split(":")
    path = disk(name, *(image or [None]), size=size)
    command += ["-drive", f"if=none,id={name},format=raw,file={path},cache=unsafe",
                "-device", f"virtio-blk-pci,drive={name},serial={name}"]
tpm = None
if args.tpm:
    state = work / "tpm"
    state.mkdir(exist_ok=True)
    socket = work / "tpm.sock"
    tpm = subprocess.Popen([os.environ["SWTPM"], "socket", "--tpm2", "--tpmstate", f"dir={state}",
                            "--ctrl", f"type=unixio,path={socket}", "--flags", "startup-clear"],
                           stderr=subprocess.DEVNULL)
    while not socket.exists():
        time.sleep(0.05)
    command += ["-chardev", f"socket,id=tpm,path={socket}", "-tpmdev", "emulator,id=tpm0,chardev=tpm",
                "-device", "tpm-crb,tpmdev=tpm0"]
command += args.qemu

log = work / f"{args.scenario.stem}.log"
start = time.time()
with log.open("wb") as output:
    machine = subprocess.Popen(command, stdin=subprocess.DEVNULL, stdout=output, stderr=output)
    end = None
    size, changed = 0, start
    while end is None:
        time.sleep(1)
        now = time.time()
        if log.stat().st_size != size:
            size, changed = log.stat().st_size, now
        if machine.poll() is not None:
            end = "powered off"
        elif "emergency mode" in log.read_text(errors="replace"):
            end = "EMERGENCY MODE"
        elif now - start > args.timeout or now - changed > 180:
            end = "TIMEOUT"
    if machine.poll() is None:
        machine.kill()
        machine.wait()
if tpm:
    tpm.terminate()
seen = None
for line in log.read_text(errors="replace").splitlines():
    line = re.sub(r"\x1b\[[0-9;?]*[A-Za-z]", "", line).rstrip()
    if re.search(r"S5 |Failed to start|FAILED|panic", line):
        line = re.sub(r"^\[\s*[\d.]+\]\s*\w+\[\d+\]: ", "", line)
        if line != seen:
            print(line)
        seen = line
print(f"--- {args.scenario.stem}: {end} after {time.time() - start:.0f} s, log {log}")
sys.exit(end != "powered off")
