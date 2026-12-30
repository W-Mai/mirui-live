#!/usr/bin/env python3
"""Hands-free build + auto-bootloader + flash for `mirui-live` on ESP-Mosaico (ESP32-S31)."""

import argparse
import glob
import os
import shutil
import subprocess
import sys
import termios
import time

IMAGE_PATH = "/tmp/mirui-live-esp32s31-mosaico-merged.bin"
ESPFLASH_BIN = (
    os.environ.get("ESPFLASH")
    or ("/tmp/espflash-s31-bin/bin/espflash" if os.path.exists("/tmp/espflash-s31-bin/bin/espflash") else None)
    or shutil.which("espflash")
    or "espflash"
)
PROJECT_DIR = os.path.dirname(os.path.abspath(__file__))


def list_usbmodems():
    return sorted(glob.glob("/dev/cu.usbmodem*"))


def usb_pid_for_esp():
    out = subprocess.check_output(
        ["ioreg", "-p", "IOUSB", "-l", "-w", "0"], text=True, errors="ignore"
    )
    pids = set()
    block = []
    for line in out.splitlines():
        if "+-o " in line:
            text = "\n".join(block)
            if '"idVendor" = 12346' in text:
                for l in block:
                    if '"idProduct" =' in l:
                        try:
                            pids.add(int(l.split("=")[1].strip()))
                        except ValueError:
                            pass
            block = [line]
        else:
            block.append(line)
    text = "\n".join(block)
    if '"idVendor" = 12346' in text:
        for l in block:
            if '"idProduct" =' in l:
                try:
                    pids.add(int(l.split("=")[1].strip()))
                except ValueError:
                    pass
    return pids


def send_raw(port, payload: bytes):
    fd = os.open(port, os.O_RDWR | os.O_NOCTTY | os.O_NONBLOCK)
    try:
        attrs = termios.tcgetattr(fd)
        attrs[0] = 0
        attrs[1] = 0
        attrs[2] = termios.CS8 | termios.CREAD | termios.CLOCAL
        attrs[3] = 0
        termios.tcsetattr(fd, termios.TCSANOW, attrs)
        os.write(fd, payload)
        time.sleep(0.08)
    finally:
        os.close(fd)


def ensure_download_mode():
    pids = usb_pid_for_esp()
    if 0x0020 in pids:
        ports = list_usbmodems()
        if ports:
            print(f"Already in ROM download mode on {ports[0]}")
            return ports[0]

    ports = list_usbmodems()
    if 0x3031 in pids and ports:
        print(f"Sending BOOT to mirui showcase firmware on {ports[0]}...")
        send_raw(ports[0], b"BOOT\r\n")
    elif 0x3032 in pids and ports:
        print(f"Sending MIRUI_BOOT magic to mirui-live firmware on {ports[0]}...")
        send_raw(ports[0], b"\x00MIRUI_BOOT\x00")
    else:
        raise RuntimeError(f"ESP-Mosaico not found (active PIDs: {[hex(p) for p in pids]})")

    for _ in range(40):
        time.sleep(0.15)
        if 0x0020 in usb_pid_for_esp():
            new_ports = list_usbmodems()
            if new_ports:
                time.sleep(0.25)
                print(f"ROM download mode ready on {new_ports[0]}!")
                return new_ports[0]
    raise RuntimeError("Timed out waiting for ROM download mode (PID 0x0020)")


def build_image():
    env = os.environ.copy()
    env["PATH"] = (
        f"{os.path.expanduser('~')}/.rustup/toolchains/stable-aarch64-apple-darwin/bin:"
        f"{os.path.expanduser('~')}/.cargo/bin:/opt/homebrew/bin:{env.get('PATH', '')}"
    )
    subprocess.check_call(["cargo", "build", "--release"], cwd=PROJECT_DIR, env=env)
    elf = os.path.join(
        PROJECT_DIR, "target/riscv32imafc-unknown-none-elf/release/mirui-live-esp32s31-mosaico"
    )
    # Hard safety gate: never flash an ELF with < 40 KiB HP SRAM `.stack` headroom!
    # (`LivePreview::rebuild` -> `build_preview` -> `MosaicoPlugin::build` peaks ~28.5 KiB + IRQ margin.)
    import struct
    raw = open(elf, "rb").read()
    e_shoff, = struct.unpack_from("<I", raw, 32)
    e_shentsize, e_shnum, e_shstrndx = struct.unpack_from("<HHH", raw, 46)
    shstr_off, = struct.unpack_from("<I", raw, e_shoff + e_shstrndx * e_shentsize + 16)
    stack_size = None
    for i in range(e_shnum):
        off = e_shoff + i * e_shentsize
        sh_name, _t, _f, _a, _o, sh_size = struct.unpack_from("<IIIIII", raw, off)
        name = raw[shstr_off + sh_name : raw.index(b"\0", shstr_off + sh_name)].decode()
        if name == ".stack":
            stack_size = sh_size
            break
    if stack_size is None or stack_size < 40 * 1024:
        raise RuntimeError(
            f"Refusing to flash: HP SRAM .stack is only {stack_size} B (need >= 40 KiB) — trim rwtext_hook.x!"
        )
    print(f"HP SRAM .stack headroom OK: {stack_size / 1024:.1f} KiB")
    subprocess.check_call(
        [
            ESPFLASH_BIN,
            "save-image",
            "--chip",
            "esp32s31",
            "--flash-size",
            "16mb",
            "--flash-freq",
            "80mhz",
            "--flash-mode",
            "dio",
            "--merge",
            "--skip-padding",
            elf,
            IMAGE_PATH,
        ],
        cwd=PROJECT_DIR,
        env=env,
    )


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--build", action="store_true")
    ap.add_argument("--no-flash", action="store_true")
    args = ap.parse_args()

    if args.build:
        build_image()

    if not args.no_flash:
        port = ensure_download_mode()
        subprocess.check_call(
            [
                "uvx",
                "--from",
                "esptool",
                "esptool",
                "--chip",
                "esp32s31",
                "--port",
                port,
                "--baud",
                "921600",
                "--before",
                "default-reset",
                "--after",
                "hard-reset",
                "write-flash",
                "--flash-mode",
                "keep",
                "--flash-freq",
                "keep",
                "--flash-size",
                "keep",
                "0x0",
                IMAGE_PATH,
            ]
        )
        for _ in range(30):
            time.sleep(0.2)
            if 0x3032 in usb_pid_for_esp():
                print(f"mirui-live USB-HS ready on {list_usbmodems()}!")
                return 0
        print("Warning: PID 0x3032 not seen yet", file=sys.stderr)
    return 0


if __name__ == "__main__":
    sys.exit(main())
