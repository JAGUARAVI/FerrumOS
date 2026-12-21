# FerrumOS top-level build.
#
#   make            build everything (userland, initrd, kernel, loaders, disk images)
#   make run        boot the BIOS image in QEMU (KVM when available)
#   make run-uefi   boot the UEFI image with OVMF
#   make test       BIOS + UEFI serial test suite (logs in build/)
#   make help       list targets
#
# Artifacts land in build/ except the loaders (boot/uefi/BOOTX64.EFI and
# boot/uefi/obj/) and cargo's own kernel/target/.  No sudo, no root, no network.

SHELL := /bin/bash

# ---- test acceleration ---------------------------------------------------
# Test workdirs hold 384-512 MiB sparse images; /dev/shm keeps them off the
# nearly-full root filesystem.  Every test still runs and still boots.
TEST_TMPDIR     ?= /dev/shm
export TMPDIR   := $(TEST_TMPDIR)
QEMU_SLOT_DIR   ?= /tmp/ferrum-qemu-slots
export QEMU_SLOT_DIR
# Admit at most nproc QEMU guests at once.  Ten single-vCPU TCG guests on a
# four-vCPU host starve each other and turn into serial timeouts; queuing them
# lowers total wall time without dropping a test.  QEMU_SLOTS overrides.
export PATH := $(CURDIR)/tools/qemu-slots:$(PATH)

# ---- configuration -------------------------------------------------------
BUILD        := build
KERNEL_DIR   := kernel
KERNEL_ELF   := $(KERNEL_DIR)/target/x86_64-unknown-none/release/ferrum-kernel
KERNEL_BIN   := $(BUILD)/kernel.bin
INITRD       := $(BUILD)/initrd.img
# The kernel embeds build/initrd.img.  Its recipe is content-addressed so a
# byte-identical rebuild does not relink the kernel: mkinitrd rewrites the
# image only when the bytes differ, and this stamp records the hash the
# kernel was last built from.
INITRD_STAMP := $(BUILD)/.initrd-stamp
STAGE1       := $(BUILD)/stage1.bin
STAGE2       := $(BUILD)/stage2.bin
UEFI_LOADER  := boot/uefi/BOOTX64.EFI
ESP_IMG      := $(BUILD)/efi-fat.img
# Data partition: FerrumFS2 (format version 2).  There is no other
# on-disk data format; tests and hostfs all use this image.
FFS2_IMG     := $(BUILD)/ffs2.img
SYSTEM_FONT_FILES := $(wildcard system/fonts/*.ttf system/fonts/*.otf system/fonts/*.bdf)
SYSTEM_FONT_LICENSES := $(wildcard system/fonts/licenses/*)
BIOS_IMG     := $(BUILD)/ferrum-bios.img
UEFI_IMG     := $(BUILD)/ferrum-uefi.img
MODULE_BUILD := $(BUILD)/modules
MODULE_KOS   := $(MODULE_BUILD)/fmodtest.ko $(MODULE_BUILD)/fmodbad.ko \
                $(MODULE_BUILD)/fmodfail.ko
MODULE_CLANG ?= clang
MODULE_CFLAGS := -target x86_64-unknown-none -O2 -ffreestanding -fno-pic \
                 -fno-pie -fno-stack-protector -mno-red-zone -mno-sse \
                 -mno-mmx -mcmodel=kernel -fno-asynchronous-unwind-tables \
                 -fno-unwind-tables -fno-common
BOOT_STAMP   := $(BUILD)/.boot-stamp
ESP_MB       := 64
FS_MB        := 384
DISK_MB      := 512
QEMU         := qemu-system-x86_64

OVMF_CODE := /usr/share/edk2/x64/OVMF_CODE.4m.fd
OVMF_VARS := /usr/share/edk2/x64/OVMF_VARS.4m.fd

# The desktop is a first-class user program; `make gui` boots it.
DESKTOP_ELF := $(BUILD)/user/desktop.elf

# Native Boa JS runtime.  It is far too large for the embedded initrd, so it
# is injected into the FerrumFS partition as /bin/js and spawned by path.
BOA_STAMP   := $(BUILD)/boa/libboa_engine.rlib
TLS_STAMP   := $(BUILD)/tls/libferrum_tls.rlib
TLS_SRCS    := third_party/tls/build.sh third_party/tls/Cargo.toml \
               third_party/tls/Cargo.lock third_party/tls/.cargo/config.toml \
               $(wildcard third_party/tls/ferrum-tls/src/*.rs) \
               third_party/tls/ferrum-tls/Cargo.toml \
               $(wildcard third_party/tls/ferrum-heap/src/*.rs) \
               third_party/tls/ferrum-heap/Cargo.toml
BOA_SRCS    := $(shell find third_party/boa/boa third_party/boa/std -type f \( -name '*.rs' -o -name 'Cargo.toml' \) | LC_ALL=C sort)
JS_ELF      := $(BUILD)/diskbin/js
WAYLAND_STAMP := $(BUILD)/.wayland-stamp
WAYLAND_ELF := $(BUILD)/diskbin/wayland
WL_CLIENT_ELF := $(BUILD)/diskbin/wl_shm_client
WAYLAND_NATIVE_ELF := $(BUILD)/diskbin/wayland-native
WL_NATIVE_CLIENT_ELF := $(BUILD)/diskbin/wlclient-native
WL_DESKTOP_ELF := $(BUILD)/diskbin/ferrum-desktop
WEBVIEW_ELF := $(BUILD)/diskbin/webview
WAYLAND_SRCS := $(wildcard user/wayland/*.rs) user/wayland/build.sh \
                user/user.ld user/userlib.rs user/validate.sh \
                tests/wayland/wl_shm_client.c
WL_DESKTOP_SRCS := $(wildcard user/desktop/*.rs) user/desktop/*.sh \
                   $(wildcard user/wayland/*.rs) user/user.ld \
                   user/userlib.rs user/settings_core.rs user/validate.sh kernel/src/font.rs
DBUS_STAMP := $(BUILD)/.dbus-stamp
DBUSD_ELF := $(BUILD)/diskbin/dbusd
DBUS_ELF := $(BUILD)/diskbin/dbus
DBUS_DEMO_ELF := $(BUILD)/diskbin/dbus-demo
DBUS_SELFTEST_ELF := $(BUILD)/diskbin/dbus-selftest
DBUS_TEST_SERVICE_ELF := $(BUILD)/diskbin/dbus-test-service
DBUS_SRCS := $(wildcard user/dbus/*.rs) user/dbus/build.sh \
             user/user.ld user/userlib.rs user/validate.sh
USER_STAMP  := $(BUILD)/.user-stamp
HOSTFS_BIN  := hostfs/target/release/hostfs
FFS2_TOOLS_STAMP := $(BUILD)/.ffs2-tools-stamp
# Writable auth seed (/disk/etc).  Generated on the host with the same
# Argon2id/PHC code the guest uses; the test password is documented in
# tests/auth/seed.rs (fixture only, fixed salts for reproducibility).
AUTH_SEED_BIN := $(BUILD)/auth-seed
AUTH_ETC      := $(BUILD)/auth-etc
AUTH_ETC_STAMP := $(AUTH_ETC)/.stamp
PAM_STAMP     := $(BUILD)/.pam-stamp
PAM_LIBS      := $(BUILD)/pam/libpam.so.0 $(BUILD)/pam/libpam_unix.so \
                 $(BUILD)/pam/libpam_permit.so $(BUILD)/pam/libpam_deny.so \
                 $(BUILD)/pam/libpam_limits.so $(BUILD)/pam/libpam_env.so \
                 $(BUILD)/pam/libpam_nologin.so $(BUILD)/pam/libpam_systemd.so \
                 $(BUILD)/pam/libpam_loginuid.so $(BUILD)/pam/libpam_securetty.so \
                 $(BUILD)/pam/libpam_motd.so $(BUILD)/pam/libpam_mail.so \
                 $(BUILD)/pam/libpam_umask.so $(BUILD)/pam/libpam_faillock.so \
                 $(BUILD)/pam/libpam_pwquality.so $(BUILD)/pam/libpam_keyinit.so \
                 $(BUILD)/pam/libpam_gnome_keyring.so \
                 $(BUILD)/pam/libpam_access.so $(BUILD)/pam/libpam_time.so \
                 $(BUILD)/pam/libpam_group.so $(BUILD)/pam/libpam_faildelay.so \
                 $(BUILD)/pam/libpam_mkhomedir.so \
                 $(BUILD)/pam/pamtest
DM_STAMP      := $(BUILD)/.dm-stamp
DM_ELFS       := $(BUILD)/diskbin/greeter $(BUILD)/diskbin/ferrum-session \
                 $(BUILD)/diskbin/dm-auth $(BUILD)/diskbin/dm

AUTH_ETC_FILES := $(AUTH_ETC)/etc/passwd $(AUTH_ETC)/etc/group \
                  $(AUTH_ETC)/etc/shadow $(AUTH_ETC)/etc/hostname \
                  $(AUTH_ETC)/etc/pam.d/login $(AUTH_ETC)/etc/pam.d/su \
                  $(AUTH_ETC)/etc/pam.d/passwd $(AUTH_ETC)/etc/pam.d/ferrum-dm \
                  $(AUTH_ETC)/etc/pam.d/pamtest $(AUTH_ETC)/etc/pam.d/pamdeny \
                  $(AUTH_ETC)/etc/pam.d/pampermit $(AUTH_ETC)/etc/pam.d/pamnologin \
                  $(AUTH_ETC)/etc/pam.d/pamlock $(AUTH_ETC)/etc/pam.d/pamtty \
                  $(AUTH_ETC)/etc/pam.d/pambad $(AUTH_ETC)/etc/pam.d/sshd \
                  $(AUTH_ETC)/etc/pam.d/ferrum-auth \
                  $(AUTH_ETC)/etc/pam.d/ferrum-account \
                  $(AUTH_ETC)/etc/pam.d/ferrum-password \
                  $(AUTH_ETC)/etc/security/limits.conf \
                  $(AUTH_ETC)/etc/security/securetty $(AUTH_ETC)/etc/login.defs \
                  $(AUTH_ETC)/etc/environment $(AUTH_ETC)/etc/motd \
                  $(AUTH_ETC)/etc/security/access.conf \
                  $(AUTH_ETC)/etc/security/time.conf \
                  $(AUTH_ETC)/etc/security/group.conf $(AUTH_ETC)/etc/skel/.profile \
                  $(AUTH_ETC)/etc/pam.d/pamaccess $(AUTH_ETC)/etc/pam.d/pamtime \
                  $(AUTH_ETC)/etc/pam.d/pamgroup $(AUTH_ETC)/etc/pam.d/pamhomedir \
                  $(AUTH_ETC)/etc/pam.d/pamdelay $(AUTH_ETC)/etc/pam.d/pamknown \
                  $(AUTH_ETC)/etc/pam.d/pamjump $(AUTH_ETC)/etc/pam.d/pamjumpbad \
                  $(AUTH_ETC)/etc/pam.d/pamsubstack \
                  $(AUTH_ETC)/etc/pam.d/pamhist \
                  $(AUTH_ETC)/var/mail/ferrum $(AUTH_ETC)/var/log/lastlog

# Use KVM only when the device node is actually usable.  `-cpu host` is
# required for KVM; TCG falls back to `-cpu max` for reproducible runs.
KVM_OK := $(shell test -r /dev/kvm -a -w /dev/kvm && echo yes)

# Source sets that drive each build step.
USER_SRCS   := $(wildcard user/programs/*.rs) $(wildcard user/programs/pkg_impl/*.rs) $(wildcard user/gui/*.rs) user/tui.rs \
               $(wildcard user/js/*.rs) $(wildcard user/js/*.js) \
               $(wildcard user/browser/*.rs) $(wildcard user/webview/*.rs) $(wildcard user/userlib.rs) \
               $(wildcard user/auth/*.rs) user/authflow.rs user/settings_core.rs \
               $(wildcard user/dbus/*.rs) \
               $(wildcard user/pulse/*.rs) \
               $(wildcard system/dbus-1/services/*.service) \
               $(wildcard user/native_ld/*.rs) $(wildcard user/native_ld/*.ld) \
               user/native_ld/build.sh \
               user/build.sh user/validate.sh user/user.ld
KERNEL_SRCS := $(wildcard $(KERNEL_DIR)/src/*) \
               $(wildcard $(KERNEL_DIR)/src/ffs2_rw/*) \
               $(wildcard $(KERNEL_DIR)/src/linux_abi/*) \
               $(KERNEL_DIR)/Cargo.toml $(KERNEL_DIR)/Cargo.lock \
               $(KERNEL_DIR)/linker.ld $(KERNEL_DIR)/.cargo/config.toml \
               $(wildcard ffs2/core/src/*.rs) \
               $(wildcard kernel/ffs2_core/src/*.rs) kernel/ffs2_core/Cargo.toml \
               $(wildcard gpu/core/src/*.rs) gpu/core/Cargo.toml \
               $(wildcard kernel/gpu_core/src/*.rs) kernel/gpu_core/Cargo.toml
LINUX_FIXTURE := compat/artifacts/linux-hello
BOOT_SRCS   := boot/stage1.S boot/stage2.S tools/build_boot.sh
UEFI_SRCS   := boot/uefi/loader.c boot/uefi/efi.h boot/uefi/bootinfo.h \
               boot/uefi/trampoline.S boot/uefi/trampoline_blob.S \
               boot/uefi/uefi.ld tools/build_uefi.sh

.PHONY: all image userland initrd kernel uefi bios esp run run-uefi hostfs \
        test test-bios test-uefi test-selftest check-stack test-stack test-fs test-fs-ahci test-ext4 test-exfat test-ntfs test-4kn test-fat12-16 test-ffs2 test-ffs2-rw test-ffs2-snap test-ffs2-perf test-largefile test-vfs-dynamic ffs2-tools ffs2-image ffs2-inspect test-net test-net-e1000e test-net-msix test-net-maturity test-net-ab test-dhcp6 test-net-rtl8139 test-net-link test-net-vlan test-ipv6 test-linux test-aslr test-settings test-vfs-tools \
        test-evdev test-threads test-gui test-gui-uefi test-browser test-browser-tls test-browser-http2 test-browser-img test-browser-external test-usb \
        test-modules test-swap \
        test-usb-storage test-usb-hub test-usb3 test-wifi test-net-sockets test-tcp-server test-tcp-m4 test-irq test-smp test-shell test-shelljobs test-svcd test-shell-edit test-userland test-larp test-status test-tui test-flex-opentui test-cwd test-ls-bigdir test-name-max test-nativejs test-dom test-security test-auth test-pkg test-pkg-host test-pkg-repo test-pkg-large-read gui screenshot verify check-docs clean distclean help \ test-pam test-pam-session test-pam-maturity test-dm test-dm-hyprland test-dm-sddm test-dm-sway test-dm-gnome test-dm-plasma test-dm-x11 test-sddm-full test-gdm-full \
        test-ipv4-frag \
        test-ptyjob test-dash-job test-nativepty test-exec test-native-linux test-bash-plugins test-zsh-module \
        sdk sdk-musl sdk-tcc sdk-rust test-sdk test-sdk-guest test-sdk-shipped test-sdk-cc test-sdk-rust-std test-sdk-full-runtime test-sdk-full test-farm kernel-remote \
        toolchain-image test-toolchain toolchain-pkg test-toolchain-pkg \
        test-toolchain-full toolchain-gcc-pkg toolchain-pkg-volumes \
        test-toolchain-package \
        bench-pipe test-pipe test-drm test-gpu test-nativeapi test-nativeabi test-nativedyn test-nativefork test-wayland test-libwayland test-wayland-native test-wayland-tiling test-wayland-clipboard test-desktop full-image test-full-image test-gui-shell test-settings-gui test-audio test-audio-alsa test-audio-mmap test-audio-session test-x11 x11-artifacts test-de \
        test-gnome-pkg test-webview test-gnome-gpu \
        test-gnome-nested-gpu test-x11-apps \
        test-blitz test-blitz-host test-blitz-guest test-blitz-uefi test-browser-native test-browser-native-abi \
        test-virtio test-virtio-blk test-virtio-net test-abi-perf test-gtk test-firefox test-firefox-window test-firefox-window-page test-firefox-window-net test-firefox-window-audio test-firefox-audio-headless test-firefox-window-nss test-firefox-log-evidence test-vulkan test-vulkan-compute test-egl test-virgl test-egl-gbm test-dmabuf test-gl-clients \
        test-de-hyprland hyprland-stage \
        test-pmm test-pmm-ab test-mmap-arena test-launcher-cycles test-linux-fault-signal test-uffd test-console-drm test-uptime test-linux-xproc-scm \
        test-waitq test-procsys test-perf bench-ipc-waitq test-facilities test-pkeys test-landlock test-secretmem test-lsm test-abi-matrix

# ---- primary targets -----------------------------------------------------

all: image
	@echo
	@echo "FerrumOS images:"
	@ls -lh $(BIOS_IMG) $(UEFI_IMG)
	@echo "  boot: make run        (BIOS)"
	@echo "        make run-uefi   (UEFI)"

image: $(BIOS_IMG) $(UEFI_IMG) $(FFS2_IMG)

# ---- userland and initrd -------------------------------------------------
# user/build.sh compiles user/programs/*.rs into build/user/*.elf and validates
# each ELF (static ET_EXEC @ USER_BASE+4 MiB, no PT_INTERP, <=1 MiB).
# mkinitrd.py then packs them plus /etc/motd and /etc/version.  The archive is
# embedded in the kernel with include_bytes!, so it must exist before cargo.

$(BOA_STAMP): $(BOA_SRCS) third_party/boa/Cargo.toml third_party/boa/Cargo.lock \
              third_party/boa/build.sh third_party/boa/.cargo/config.toml
	@mkdir -p $(BUILD)
	@echo "[1/2] vendored Boa (no_std, LTO)"
	@./third_party/boa/build.sh

$(TLS_STAMP): $(TLS_SRCS) $(wildcard third_party/tls/vendor/*/Cargo.toml)
	@mkdir -p $(BUILD)
	@echo "[1/2] vendored rustls (no_std, pure Rust)"
	@./third_party/tls/build.sh

$(USER_STAMP): $(USER_SRCS) $(BOA_STAMP) $(TLS_STAMP)
	@mkdir -p $(BUILD)
	@echo "[1-2/7] userland"
	@set -eu; \
	log=$(BUILD)/user-build.log; \
	if ./user/build.sh >$$log 2>&1; then \
	    cat $$log; \
	else \
	    cat $$log >&2; \
	    echo "error: userland build failed (see $$log)" >&2; \
	    exit 1; \
	fi
	@echo "[2/7] native SDK (C/C++/Rust samples into build/user)"
	@set -eu; \
	# A clean clone has no tools/ferrum-sdk/sysroot; generate it here so
	# `make` works from scratch instead of failing with "sysroot missing".
	if [ ! -d $(SDK_DIR)/sysroot ]; then $(SDK_DIR)/install.sh >/dev/null; fi; \
	if python3 tools/sdk_samples.py > $(BUILD)/sdk-samples.log 2>&1; then \
	    tail -3 $(BUILD)/sdk-samples.log; \
	else \
	    cat $(BUILD)/sdk-samples.log >&2; \
	    echo "error: SDK sample build failed" >&2; \
	    exit 1; \
	fi
	@touch $@

$(JS_ELF): $(USER_STAMP)
	@test -f $@

# Native mmap-arena probe.  It is a diagnostic, not a shipped program, so it
# is built from tests/mm/ instead of being auto-discovered from
# user/programs/*.rs (which every stream shares and mkinitrd packs).
MMAPARENA_ELF := $(BUILD)/user/mmaparena.elf

$(MMAPARENA_ELF): tests/mm/mmaparena.rs user/userlib.rs user/user.ld
	@mkdir -p $(BUILD)/user
	@rustc --edition 2021 --crate-type bin --target x86_64-unknown-linux-gnu \
	    -C opt-level=2 -C panic=abort -C debuginfo=0 -C strip=debuginfo \
	    -C codegen-units=1 -C relocation-model=static -C code-model=large \
	    -C no-redzone=yes -C force-frame-pointers=no \
	    -C link-arg=-T$(CURDIR)/user/user.ld -C link-arg=-nostdlib \
	    -C link-arg=-no-pie -C link-arg=-Wl,--no-dynamic-linker \
	    -C link-arg=-Wl,--build-id=none -C link-arg=-Wl,-z,noexecstack \
	    -C link-arg=-Wl,--gc-sections \
	    tests/mm/mmaparena.rs -o $@
	@echo "  mmaparena.elf     $$(stat -c %s $@) bytes"

# The desktop is one product: a Wayland *client* (`ferrum-desktop`) and the
# compositor it connects to (`wayland-native`).  Both ship in the base initrd
# so a plain `gui` works on a fresh image; the desktop tests inject the same
# two binaries from build/diskbin, so these staged copies are the shipping
# path only.  mkinitrd packs every build/user/*.elf, which is why they are
# copied there rather than referenced.
GUI_IMAGE_ELVES := $(BUILD)/user/wayland-native.elf $(BUILD)/user/ferrum-desktop.elf

$(BUILD)/user/wayland-native.elf: $(WAYLAND_NATIVE_ELF)
	@mkdir -p $(BUILD)/user
	@cp $< $@
	@echo "  wayland-native.elf $$(stat -c %s $@) bytes (shipped in initrd)"

$(BUILD)/user/ferrum-desktop.elf: $(WL_DESKTOP_ELF)
	@mkdir -p $(BUILD)/user
	@cp $< $@
	@echo "  ferrum-desktop.elf $$(stat -c %s $@) bytes (shipped in initrd)"

$(INITRD): $(USER_STAMP) $(GUI_IMAGE_ELVES) tools/mkinitrd.py
	@mkdir -p $(BUILD)
	@python3 tools/mkinitrd.py -o $@
# ---- kernel --------------------------------------------------------------
# kernel/.cargo/config.toml pins x86_64-unknown-none, a static link at
# 0x100000 and linker.ld.  The ELF is converted to the flat binary both
# loaders expect.

$(LINUX_FIXTURE): compat/linux_hello.S compat/linux_hello.ld compat/build-fixture.sh
	@mkdir -p compat/artifacts
	@sh compat/build-fixture.sh >/dev/null

# The stamp changes only when the initrd *bytes* change.  It must not be
# touched on an identical rebuild: the kernel target compares its mtime, and
# a touch would force a relink for an unchanged image.
$(INITRD_STAMP): $(INITRD)
	@sha256sum $(INITRD) | cut -d' ' -f1 > $@.tmp
	@if cmp -s $@.tmp $@; then rm -f $@.tmp; else mv $@.tmp $@; fi

$(KERNEL_BIN): $(INITRD_STAMP) $(KERNEL_SRCS) $(LINUX_FIXTURE)
	@mkdir -p $(BUILD)
	@echo "[3/7] kernel"
	@set -eu; cd $(KERNEL_DIR) && cargo build --release
	@set -eu; objcopy -O binary $(KERNEL_ELF) $@
	@printf '      %s %s bytes\n' "$@" "$$(stat -c%s $@)"

kernel: $(KERNEL_BIN)

# Build the kernel on the KVM host and copy build/kernel.bin back.  The
# remote target/ cache makes an incremental kernel build take well under a
# minute; the local host is the slow path.
kernel-remote:
	@echo "[remote] kernel on the KVM host"
	@set -eu; tools/remote_kernel_build.sh

# ---- boot loaders --------------------------------------------------------
# BIOS: 512-byte MBR + 64-sector stage2, built with gcc/ld/objcopy (32-bit).

$(BOOT_STAMP): $(BOOT_SRCS)
	@mkdir -p $(BUILD)
	@echo "[4/7] BIOS stage1+stage2"
	@set -eu; ./tools/build_boot.sh
	@touch $@

bios: $(BOOT_STAMP)

# The stamp exists so the loaders are built once per source change; the two
# binaries are real prerequisites of the disk images, so rebuild them if a
# previous `make clean` or manual delete removed them.
$(STAGE1) $(STAGE2): $(BOOT_STAMP)
	@set -eu; [ -f $(STAGE1) ] && [ -f $(STAGE2) ] || ./tools/build_boot.sh

# UEFI: freestanding PE32+ application built with clang + lld-link.
$(UEFI_LOADER): $(UEFI_SRCS)
	@echo "[5/7] UEFI loader"
	@set -eu; bash tools/build_uefi.sh >/dev/null
	@printf '      %s %s bytes\n' "$@" "$$(stat -c%s $@)"

uefi: $(UEFI_LOADER)

# ---- data partitions -----------------------------------------------------
# The normal build puts FerrumFS2 in MBR partition 2 (type 0x99).  It is
# written at LBA 135168 (66 MiB); the 64 MiB ESP and the 512 MiB hybrid image
# leave room for a 384 MiB data partition.  mkdisk copies payloads sparsely,
# so the images stay small on disk.  FerrumFS2 is the only data format.

$(FFS2_TOOLS_STAMP): $(wildcard ffs2/core/src/*.rs) $(wildcard ffs2/mkfs/src/*.rs) \
                     $(wildcard ffs2/writer/src/*.rs) $(wildcard ffs2/reader/src/*.rs) \
                     $(wildcard ffs2/fsck/src/*.rs) ffs2/Cargo.toml ffs2/Cargo.lock
	@mkdir -p $(BUILD)
	@echo "[5a/7] FerrumFS2 host tools"
	@cargo build --release --manifest-path ffs2/Cargo.toml
	@touch $@

$(AUTH_SEED_BIN): tests/auth/seed.rs $(wildcard tests/pam/pam.d/*) \
                   tests/pam/access.conf tests/pam/time.conf tests/pam/group.conf \
                   tests/pam/limits.conf tests/pam/environment tests/pam/securetty \
                   tests/pam/login.defs tests/pam/motd tests/pam/mail-ferrum \
                   tests/pam/lastlog $(wildcard user/auth/*.rs) \
                  tests/pam/pam.d/login tests/pam/pam.d/su tests/pam/pam.d/passwd \
                  tests/pam/pam.d/sshd tests/pam/pam.d/ferrum-dm tests/pam/pam.d/pamtest \
                  tests/pam/pam.d/ferrum-auth tests/pam/pam.d/ferrum-account \
                  tests/pam/pam.d/ferrum-password tests/pam/pam.d/pamlock \
                  tests/pam/pam.d/pamtty tests/pam/pam.d/pambad \
                  tests/pam/pam.d/pamdeny tests/pam/pam.d/pampermit \
                  tests/pam/pam.d/pamnologin tests/pam/limits.conf \
                  tests/pam/pam.d/common-auth tests/pam/pam.d/common-account \
                  tests/pam/pam.d/common-password tests/pam/pam.d/common-session \
                  tests/pam/pam.d/gdm-password tests/pam/pam.d/sddm \
                  tests/pam/pam.d/polkit-1 tests/pam/pam.d/ferrum-dm-x11 \
                  tests/pam/pam.d/ferrum-sddm \
                  tests/pam/environment tests/pam/securetty tests/pam/login.defs \
                  tests/pam/motd tests/pam/mail-ferrum tests/pam/lastlog
	@mkdir -p $(BUILD)
	@echo "[5a/7] auth seed generator"
	@rustc --edition 2021 -O tests/auth/seed.rs -o $@

# The seed copies tests/pam/pam.d/*, limits.conf, environment, securetty and
# the service files into $(AUTH_ETC).  Without these prerequisites a new
# pam.d service (e.g. ferrum-sddm from the greeter lane) never regenerated
# the seed and mkffs2 failed with "missing host file".
# tests/auth/seed.rs embeds these files with include_str!, so every one of
# them is a real prerequisite: editing access.conf/time.conf/group.conf and
# re-running `make` otherwise left the old content in build/auth-etc.
$(AUTH_ETC_STAMP): $(AUTH_SEED_BIN) $(wildcard tests/pam/pam.d/*) \
                   tests/pam/limits.conf tests/pam/limits.d-nofile.conf \
                   tests/pam/environment tests/pam/securetty \
                   tests/pam/login.defs tests/pam/motd tests/pam/mail-ferrum \
                   tests/pam/lastlog tests/pam/access.conf tests/pam/time.conf \
                   tests/pam/group.conf \
                   $(wildcard system/dbus-1/services/*)
	@rm -rf $(AUTH_ETC)
	@$(AUTH_SEED_BIN) --out $(AUTH_ETC)
	@touch $@

$(AUTH_ETC_FILES): $(AUTH_ETC_STAMP)
	@test -f $@

$(FFS2_IMG): tools/mkffs2.py $(FFS2_TOOLS_STAMP) $(JS_ELF) \
             $(SYSTEM_FONT_FILES) $(SYSTEM_FONT_LICENSES) \
             system/fonts/fonts.conf system/fonts/README.md \
             tests/x11/min.xkb \
             $(wildcard system/sessions/*/*.desktop) \
             $(USER_STAMP) $(WEBVIEW_ELF) $(AUTH_ETC_STAMP) $(PAM_STAMP) $(DM_STAMP)
	@mkdir -p $(BUILD)
	@echo "[5b/7] FerrumFS2 image ($(FS_MB) MiB) + /disk/bin/js + system fonts + auth seed"
	@python3 tools/mkffs2.py --out $@ --size-mb $(FS_MB) --label FERRUM \
	    --put $(JS_ELF) /bin/js \
	    --put system/fonts/fonts.conf /etc/fonts/fonts.conf \
	    --put system/fonts/README.md /fonts/README.md \
	    --put-mode $(BUILD)/user/su.elf /bin/su 04755 \
	    --put-mode $(BUILD)/user/passwd.elf /bin/passwd 04755 \
	    --put-mode $(AUTH_ETC)/etc/passwd /etc/passwd 0644 \
	    --put-mode $(AUTH_ETC)/etc/group /etc/group 0644 \
	    --put-mode $(AUTH_ETC)/etc/shadow /etc/shadow 0600 \
	    --put-mode $(AUTH_ETC)/etc/hostname /etc/hostname 0644 \
	    --put-mode $(AUTH_ETC)/etc/pam.d/login /etc/pam.d/login 0644 \
	    --put-mode $(AUTH_ETC)/etc/pam.d/su /etc/pam.d/su 0644 \
	    --put-mode $(AUTH_ETC)/etc/pam.d/passwd /etc/pam.d/passwd 0644 \
	    --put-mode $(AUTH_ETC)/etc/pam.d/ferrum-dm /etc/pam.d/ferrum-dm 0644 \
	    --put-mode $(AUTH_ETC)/etc/pam.d/ferrum-sddm /etc/pam.d/ferrum-sddm 0644 \
	    --put-mode $(AUTH_ETC)/etc/pam.d/ferrum-dm-x11 /etc/pam.d/ferrum-dm-x11 0644 \
	    --put-mode $(AUTH_ETC)/etc/pam.d/pamtest /etc/pam.d/pamtest 0644 \
	    --put-mode $(AUTH_ETC)/etc/pam.d/pamdeny /etc/pam.d/pamdeny 0644 \
	    --put-mode $(AUTH_ETC)/etc/pam.d/pampermit /etc/pam.d/pampermit 0644 \
	    --put-mode $(AUTH_ETC)/etc/pam.d/pamnologin /etc/pam.d/pamnologin 0644 \
	    --put-mode $(AUTH_ETC)/etc/pam.d/pamlock /etc/pam.d/pamlock 0644 \
	    --put-mode $(AUTH_ETC)/etc/pam.d/pamtty /etc/pam.d/pamtty 0644 \
	    --put-mode $(AUTH_ETC)/etc/pam.d/pambad /etc/pam.d/pambad 0644 \
	    --put-mode $(AUTH_ETC)/etc/pam.d/sshd /etc/pam.d/sshd 0644 \
	    --put-mode $(AUTH_ETC)/etc/pam.d/ferrum-auth /etc/pam.d/ferrum-auth 0644 \
	    --put-mode $(AUTH_ETC)/etc/pam.d/ferrum-account /etc/pam.d/ferrum-account 0644 \
	    --put-mode $(AUTH_ETC)/etc/pam.d/ferrum-password /etc/pam.d/ferrum-password 0644 \
	    --put-mode $(AUTH_ETC)/etc/pam.d/common-auth /etc/pam.d/common-auth 0644 \
	    --put-mode $(AUTH_ETC)/etc/pam.d/common-account /etc/pam.d/common-account 0644 \
	    --put-mode $(AUTH_ETC)/etc/pam.d/common-password /etc/pam.d/common-password 0644 \
	    --put-mode $(AUTH_ETC)/etc/pam.d/common-session /etc/pam.d/common-session 0644 \
	    --put-mode $(AUTH_ETC)/etc/pam.d/gdm-password /etc/pam.d/gdm-password 0644 \
	    --put-mode $(AUTH_ETC)/etc/pam.d/sddm /etc/pam.d/sddm 0644 \
	    --put-mode $(AUTH_ETC)/etc/pam.d/polkit-1 /etc/pam.d/polkit-1 0644 \
	    --put-mode $(AUTH_ETC)/etc/pam.d/pamaccess /etc/pam.d/pamaccess 0644 \
	    --put-mode $(AUTH_ETC)/etc/pam.d/pamtime /etc/pam.d/pamtime 0644 \
	    --put-mode $(AUTH_ETC)/etc/pam.d/pamgroup /etc/pam.d/pamgroup 0644 \
	    --put-mode $(AUTH_ETC)/etc/pam.d/pamhomedir /etc/pam.d/pamhomedir 0644 \
	    --put-mode $(AUTH_ETC)/etc/pam.d/pamdelay /etc/pam.d/pamdelay 0644 \
	    --put-mode $(AUTH_ETC)/etc/pam.d/pamknown /etc/pam.d/pamknown 0644 \
	    --put-mode $(AUTH_ETC)/etc/pam.d/pamjump /etc/pam.d/pamjump 0644 \
	    --put-mode $(AUTH_ETC)/etc/pam.d/pamjumpbad /etc/pam.d/pamjumpbad 0644 \
	    --put-mode $(AUTH_ETC)/etc/pam.d/pamsubstack /etc/pam.d/pamsubstack 0644 \
	    --put-mode $(AUTH_ETC)/etc/pam.d/pamhist /etc/pam.d/pamhist 0644 \
	    --put-mode $(AUTH_ETC)/etc/security/access.conf /etc/security/access.conf 0644 \
	    --put-mode $(AUTH_ETC)/etc/security/time.conf /etc/security/time.conf 0644 \
	    --put-mode $(AUTH_ETC)/etc/security/group.conf /etc/security/group.conf 0644 \
	    --put-mode $(AUTH_ETC)/etc/security/limits.d/10-nofile.conf /etc/security/limits.d/10-nofile.conf 0644 \
	    --put-mode $(AUTH_ETC)/etc/skel/.profile /etc/skel/.profile 0644 \
	    --put-mode $(AUTH_ETC)/etc/security/limits.conf /etc/security/limits.conf 0644 \
	    --put-mode $(AUTH_ETC)/etc/security/securetty /etc/securetty 0644 \
	    --put-mode $(AUTH_ETC)/etc/login.defs /etc/login.defs 0644 \
	    --put-mode $(AUTH_ETC)/etc/environment /etc/environment 0644 \
	    --put-mode $(AUTH_ETC)/etc/motd /etc/motd 0644 \
	    --put-mode $(AUTH_ETC)/var/mail/ferrum /var/mail/ferrum 0664 \
	    --put-mode $(AUTH_ETC)/var/log/lastlog /var/log/lastlog 0644 \
	    --put $(BUILD)/diskbin/wayland-native /bin/wayland-native \
	    --put $(BUILD)/diskbin/ferrum-desktop /bin/ferrum-desktop \
	    --put $(BUILD)/diskbin/webview /bin/webview \
	    --put $(BUILD)/diskbin/greeter /bin/greeter \
	    --put $(BUILD)/diskbin/ferrum-session /bin/ferrum-session \
	    --put $(BUILD)/user/session.elf /bin/session \
	    --put $(BUILD)/diskbin/dm /bin/dm \
	    --put $(BUILD)/diskbin/sddm /bin/sddm \
	    --put $(BUILD)/diskbin/sddm-greeter /bin/sddm-greeter \
	    --put $(BUILD)/diskbin/dm-auth /bin/dm-auth \
	    --put $(BUILD)/diskbin/dbusd /bin/dbusd \
	    --put system/sddm/sddm.conf /etc/sddm.conf \
	    --put system/sddm/themes/ferrum-breeze/metadata.desktop /usr/share/sddm/themes/ferrum-breeze/metadata.desktop \
	    --put system/sddm/themes/ferrum-breeze/theme.conf /usr/share/sddm/themes/ferrum-breeze/theme.conf \
	    --put system/sessions/wayland-sessions/ferrum.desktop /usr/share/wayland-sessions/ferrum.desktop \
	    --put system/sessions/wayland-sessions/ferrum-gtk.desktop /usr/share/wayland-sessions/ferrum-gtk.desktop \
	    --put system/sessions/wayland-sessions/sway.desktop /usr/share/wayland-sessions/sway.desktop \
	    --put system/sessions/wayland-sessions/weston.desktop /usr/share/wayland-sessions/weston.desktop \
	    --put system/sessions/xsessions/ferrum-x11.desktop /usr/share/xsessions/ferrum-x11.desktop \
	    --put $(BUILD)/pam/libpam.so.0 /lib/libpam.so.0 \
	    --put $(BUILD)/pam/libpam_unix.so /lib/libpam_unix.so \
	    --put $(BUILD)/pam/libpam_permit.so /lib/libpam_permit.so \
	    --put $(BUILD)/pam/libpam_deny.so /lib/libpam_deny.so \
	    --put $(BUILD)/pam/libpam_limits.so /lib/libpam_limits.so \
	    --put $(BUILD)/pam/libpam_env.so /lib/libpam_env.so \
	    --put $(BUILD)/pam/libpam_nologin.so /lib/libpam_nologin.so \
	    --put $(BUILD)/pam/libpam_systemd.so /lib/libpam_systemd.so \
	    --put $(BUILD)/pam/libpam_loginuid.so /lib/libpam_loginuid.so \
	    --put $(BUILD)/pam/libpam_securetty.so /lib/libpam_securetty.so \
	    --put $(BUILD)/pam/libpam_motd.so /lib/libpam_motd.so \
	    --put $(BUILD)/pam/libpam_mail.so /lib/libpam_mail.so \
	    --put $(BUILD)/pam/libpam_umask.so /lib/libpam_umask.so \
	    --put $(BUILD)/pam/libpam_faillock.so /lib/libpam_faillock.so \
	    --put $(BUILD)/pam/libpam_pwquality.so /lib/libpam_pwquality.so \
	    --put $(BUILD)/pam/libpam_keyinit.so /lib/libpam_keyinit.so \
	    --put $(BUILD)/pam/libpam_gnome_keyring.so /lib/libpam_gnome_keyring.so \
	    --put $(BUILD)/pam/libpam_access.so /lib/libpam_access.so \
	    --put $(BUILD)/pam/libpam_time.so /lib/libpam_time.so \
	    --put $(BUILD)/pam/libpam_group.so /lib/libpam_group.so \
	    --put $(BUILD)/pam/libpam_faildelay.so /lib/libpam_faildelay.so \
	    --put $(BUILD)/pam/libpam_mkhomedir.so /lib/libpam_mkhomedir.so \
	    --put $(BUILD)/pam/pamtest /bin/pamtest \
	    --put tests/x11/min.xkb /share/xkb/us.xkb \
	    $(foreach f,$(SYSTEM_FONT_FILES),--put $(f) /fonts/$(notdir $(f))) \
	    $(foreach f,$(SYSTEM_FONT_LICENSES),--put $(f) /fonts/licenses/$(notdir $(f)))

ffs2-image: $(FFS2_IMG) ffs2-tools
	@truth=$$(ffs2/bin/ffs2-read --image $(FFS2_IMG) super | sed -n 's/^magic: //p'); \
	 test "$$truth" = FFS2

# Host-side FerrumFS2 inspection path (the FFS2 analogue of `make hostfs`).
ffs2-inspect: $(FFS2_IMG) ffs2-tools
	@ffs2/bin/ffs2-read --image $(FFS2_IMG) super
	@ffs2/bin/ffs2-read --image $(FFS2_IMG) ls /
	@ffs2/bin/fsck.ffs2 --check --image $(FFS2_IMG)

fs: $(FFS2_IMG)
	@$(HOSTFS_BIN) --image $(FFS2_IMG) --check

# ---- FAT32 ESP -----------------------------------------------------------
# 64 MiB FAT32 image with the UEFI loader and the kernel.  The same ESP is
# embedded in both disk images, so one USB stick boots BIOS and UEFI machines.
# An existing ESP is refreshed in place with mtools; otherwise it is created.

$(ESP_IMG): $(KERNEL_BIN) $(UEFI_LOADER)
	@mkdir -p $(BUILD)
	@echo "[6/7] FAT32 ESP ($(ESP_MB) MiB)"
	@set -eu; \
	if [ ! -f $@ ] || ! mdir -i $@ ::/ >/dev/null 2>&1; then \
	    rm -f $@; \
	    truncate -s $(ESP_MB)M $@; \
	    mkfs.vfat -F 32 -n FERRUMESP $@ >/dev/null; \
	    mmd -i $@ ::/EFI; \
	    mmd -i $@ ::/EFI/BOOT; \
	else \
	    mmd -i $@ ::/EFI 2>/dev/null || true; \
	    mmd -i $@ ::/EFI/BOOT 2>/dev/null || true; \
	fi; \
	mcopy -o -i $@ $(UEFI_LOADER) ::/EFI/BOOT/BOOTX64.EFI; \
	mcopy -o -i $@ $(KERNEL_BIN) ::/kernel.bin; \
	printf '      ESP: '; mdir -i $@ ::/ | sed -n 's/^ *\([0-9][0-9]* files.*\)/\1/p'

esp: $(ESP_IMG)

# ---- disk images ---------------------------------------------------------
# Hybrid 512 MiB images: LBA 0 MBR, LBA 1..64 stage2, LBA 128 kernel,
# LBA 2048 FAT32 ESP (type 0xEF, bootable), LBA 135168 FFS2 data (type 0x99).
# Both carry the ESP so either one boots on BIOS and UEFI firmware.

$(BIOS_IMG): $(BOOT_STAMP) $(KERNEL_BIN) $(ESP_IMG) $(FFS2_IMG)
	@echo "[7/7] BIOS disk image"
	@set -eu; python3 tools/mkdisk.py \
	    --stage1 "$(STAGE1)" --stage2 "$(STAGE2)" --kernel "$(KERNEL_BIN)" \
	    --efi "$(ESP_IMG)" --fs "$(FFS2_IMG)" --out "$@" --size-mb "$(DISK_MB)"
	@set -eu; python3 tests/net/fix_layout.py \
	    --image "$@" --kernel "$(KERNEL_BIN)" --esp "$(ESP_IMG)" --size-mb "$(DISK_MB)"

$(UEFI_IMG): $(BOOT_STAMP) $(KERNEL_BIN) $(ESP_IMG) $(FFS2_IMG)
	@echo "[7/7] UEFI disk image"
	@set -eu; python3 tools/mkdisk.py \
	    --stage1 "$(STAGE1)" --stage2 "$(STAGE2)" --kernel "$(KERNEL_BIN)" \
	    --efi "$(ESP_IMG)" --fs "$(FFS2_IMG)" --out "$@" --size-mb "$(DISK_MB)"
	@set -eu; python3 tests/net/fix_layout.py \
	    --image "$@" --kernel "$(KERNEL_BIN)" --esp "$(ESP_IMG)" --size-mb "$(DISK_MB)"

# ---- run -----------------------------------------------------------------
# `-serial stdio` gives a text console in the terminal as well as the
# graphical window; the kernel drives both from the same input queue.
#
# The default machine is `-vga none -device virtio-gpu-pci`: the kernel text
# console renders into a DRM dumb buffer, so boot messages and the shell
# prompt are visible on the virtio-gpu display, and `gui` hands that same
# scanout to the compositor without a QEMU flag change.  Add `-vga std` only
# if you want the legacy VGA text path (see docs/DESKTOP.md).

run: $(BIOS_IMG)
	@set -eu; \
	if [ "$(KVM_OK)" = yes ]; then \
	    echo "qemu: BIOS + KVM (-cpu host), 1 GiB, virtio-gpu console"; \
	    set -- -enable-kvm -cpu host; \
	else \
	    echo "qemu: BIOS + TCG (-cpu max), 1 GiB, virtio-gpu console (enable KVM for speed)"; \
	    set -- -cpu max; \
	fi; \
	exec $(QEMU) -M q35 "$$@" -m 1024 -smp 1 \
	    -nic user,model=e1000 \
	    -vga none -device virtio-gpu-pci \
	    -device virtio-tablet-pci \
	    -drive file=$(BIOS_IMG),format=raw,if=ide \
	    -serial stdio -no-reboot

# UEFI boot with OVMF.  The VARS template is copied fresh every run, so the
# system firmware image is never written to and Secure Boot stays off.

run-uefi: $(UEFI_IMG)
	@set -eu; \
	if [ ! -f $(OVMF_CODE) ] || [ ! -f $(OVMF_VARS) ]; then \
	    echo "error: OVMF not found at $(OVMF_CODE)" >&2; \
	    echo "       install the 'ovmf' (Debian) or 'edk2-ovmf' (Arch) package" >&2; \
	    exit 1; \
	fi; \
	cp -f $(OVMF_VARS) $(BUILD)/OVMF_VARS.run.fd; \
	if [ "$(KVM_OK)" = yes ]; then \
	    echo "qemu: UEFI + KVM (-cpu host), 1 GiB, virtio-gpu console"; \
	    set -- -enable-kvm -cpu host; \
	else \
	    echo "qemu: UEFI + TCG (-cpu max), 1 GiB, virtio-gpu console"; \
	    set -- -cpu max; \
	fi; \
	exec $(QEMU) -M q35 "$$@" -m 1024 -smp 1 \
	    -nic user,model=e1000 \
	    -vga none -device virtio-gpu-pci \
	    -device virtio-tablet-pci \
	    -drive if=pflash,format=raw,readonly=on,file=$(OVMF_CODE) \
	    -drive if=pflash,format=raw,file=$(BUILD)/OVMF_VARS.run.fd \
	    -drive file=$(UEFI_IMG),format=raw,if=ide \
	    -serial stdio -no-reboot

# ---- tests ---------------------------------------------------------------
# The serial harness boots the image, drives the shell, checks every case in
# tests/cases.txt, rejects panic markers, and saves a validated screenshot.
# Both firmware paths are exercised; logs stay in build/ for inspection.

test: check-stack test-selftest test-bios test-uefi
	@echo
	@echo "all test suites passed"

# Task-stack budget.  `gate` evaluates only task-entry roots (shell, netd,
# kernel workers, native/Linux syscall dispatch, IRQ dispatch) and excludes the
# 512 KiB boot stack.  A task slot is 64 KiB with a 4 KiB guard page, so the
# usable stack is 60 KiB (61,440 B).  The conservative direct-call estimator
# over-counts mutually exclusive branches and does not model indirect calls,
# tail calls or IRQ nesting, so the gate is 48 KiB (80% of usable) rather than
# the full 60 KiB.  The measured counterpart is tests/stack/stack_meter_test.py.
STACK_BUDGET ?= 49152
check-stack: $(KERNEL_ELF)
	@echo "== kernel task-stack static budget (<= $(STACK_BUDGET) B)"
	@set -eu; python3 prototypes/analyze_kernel.py gate $(KERNEL_ELF) $(STACK_BUDGET)

# Runtime counterpart: paint/scan the real 64 KiB task stacks and drive the
# mount, sys_mount, ps and IPv4-fragment paths in QEMU TCG.
test-stack: $(BIOS_IMG)
	@echo "== kernel task-stack runtime high-water (BIOS)"
	@set -eu; python3 tests/stack/stack_meter_test.py
	@echo
	@echo "kernel-stack runtime meter passed"

# ---- native C/C++/Rust SDK ------------------------------------------------
# tools/ferrum-sdk/ builds a static native-ABI C/C++/Rust toolchain from the
# host clang and rustc: crt0, a syscall-backed libc subset, a C++ runtime
# subset and the `ferrum` Rust crate.  Every produced program is an ET_EXEC at
# 0x10000400000 with no interpreter, no shared libraries and no Linux syscalls.
SDK_DIR := tools/ferrum-sdk
SDK_SRCS := $(wildcard $(SDK_DIR)/lib/src/*) $(wildcard $(SDK_DIR)/lib/include/*) \
            $(wildcard $(SDK_DIR)/lib/include/*/*) $(SDK_DIR)/lib/crt0.S \
            $(SDK_DIR)/lib/ferrum.ld $(SDK_DIR)/lib/ferrum-tls.ld \
            $(wildcard $(SDK_DIR)/samples/*) $(wildcard $(SDK_DIR)/rust/ferrum/src/*) \
            $(SDK_DIR)/rust/x86_64-ferrum.json $(SDK_DIR)/ferrum-cc.py \
            $(SDK_DIR)/ferrum-rustc.py $(SDK_DIR)/elfguard.py \
            $(SDK_DIR)/build-libs.sh $(SDK_DIR)/install.sh \
            $(wildcard tests/sdk/*)

# Host-only: build the sysroot and every sample, then check ELF shape, the
# native syscall table and the absence of any Linux ABI surface.
sdk: $(SDK_SRCS)
	@echo "== build native SDK sysroot"
	@set -eu; $(SDK_DIR)/install.sh

# The Rust SDK needs core/alloc for the custom x86_64-ferrum target.  The
# driver builds them once with cargo -Z build-std and caches the sysroot;
# the toolchain image stages those rlibs so the guest rustc needs no cargo.
sdk-rust: sdk
	@echo "== native Rust SDK (x86_64-ferrum core/alloc + ferrum crate)"
	@set -eu; tools/ferrum-sdk/ferrum-rustc tools/ferrum-sdk/samples/rust.rs \
	    -o $(BUILD)/sdk-rust

test-sdk: sdk
	@echo "== native SDK host gate (ELF/ABI, syscall table, no Linux surface)"
	@set -eu; python3 tests/sdk/sdk_test.py --no-install

# The samples that `make` itself ships in /bin, run from the stock images.
test-sdk-shipped: $(BIOS_IMG) $(UEFI_IMG)
	@echo "== SDK samples shipped in /bin (BIOS + UEFI)"
	@set -eu; python3 tests/sdk/shipped_test.py

# Guest: boot BIOS and UEFI, inject the samples into FFS2 and run them.
test-sdk-guest: test-sdk $(BIOS_IMG) $(UEFI_IMG) $(HOSTFS_BIN)
	@echo "== native SDK guest gate (BIOS + UEFI)"
	@set -eu; python3 tests/sdk/sdk_guest.py --mode both

# The full runtime: musl (ISO C11 + POSIX) and libc++ (exceptions, RTTI,
# std::thread) built for the native ABI.  This is what a program links
# against when it needs more than the in-tree subset.
sdk-musl:
	@echo "== full C/C++ runtime (musl + libc++)"
	@set -eu; third_party/musl/build-ferrum.sh
	@set -eu; third_party/musl/build-cxx.sh

# The in-guest C compiler (TinyCC) and the sysroot it compiles against.
sdk-tcc: sdk-musl
	@echo "== in-guest C compiler (TinyCC)"
	@set -eu; $(SDK_DIR)/tcc/build-guest-tcc.sh

# Guest: the compiler itself runs inside FerrumOS and builds+runs C programs.
test-sdk-cc: sdk-tcc $(BIOS_IMG) $(UEFI_IMG) $(HOSTFS_BIN)
	@echo "== in-guest C compiler gate (BIOS + UEFI)"
	@set -eu; python3 tests/sdk/cc_guest.py --mode both

# Host-built full runtime: musl ISO C/POSIX, libc++ exceptions+RTTI, pthreads.
test-sdk-full-runtime: sdk-musl $(BIOS_IMG) $(UEFI_IMG) $(HOSTFS_BIN)
	@echo "== full runtime guest gate (BIOS + UEFI)"
	@set -eu; python3 tests/sdk/full_guest.py --mode both

# Rust `std` (Vec/String/HashMap/thread/fs/println!) on the native ABI.
# Builds std with -Z build-std; the first run takes a few minutes.
test-sdk-rust-std: sdk-musl $(BIOS_IMG) $(UEFI_IMG) $(HOSTFS_BIN)
	@echo "== Rust std guest gate (BIOS + UEFI)"
	@set -eu; python3 tests/sdk/std_guest.py --mode both

# Everything: subset + full runtime + in-guest compiler + Rust std.
test-sdk-full: test-sdk test-sdk-guest test-sdk-cc test-sdk-full-runtime test-sdk-rust-std

# ---- full in-guest toolchain (Linux ABI) ---------------------------------
# The image carries pinned Clang/LLVM/lld 18.1.3, libstdc++ 13, CPython 3.12,
# Node 18.19 and rustc 1.100.  The host only copies binaries and headers; the
# guest compiles C, C++17, LLVM IR and Rust and runs Python/Node.  See
# docs/TOOLCHAIN.md and tests/toolchain/guest_toolchain_test.py.
TOOLCHAIN_IMAGE := $(BUILD)/toolchain-boot.img
TOOLCHAIN_FS_IMAGE := $(BUILD)/toolchain-ffs2.img
TOOLCHAIN_BUILDER := tools/toolchain/build_image.py

gcc-pie:
	@echo "== host-PIE GCC 13.3.0 (cc1/cc1plus ET_DYN)"
	@set -eu; tools/toolchain/build_gcc.sh

toolchain-image: $(HOSTFS_BIN) sdk-musl sdk-rust gcc-pie
	@echo "== in-guest toolchain volumes (GCC, Clang/LLVM, Python, Node, Rust)"
	@set -eu; python3 $(TOOLCHAIN_BUILDER) --out $(TOOLCHAIN_IMAGE) \
	    --fs-out $(TOOLCHAIN_FS_IMAGE)

test-toolchain: $(HOSTFS_BIN) $(KERNEL_BIN) $(STAGE1) $(STAGE2) $(ESP_IMG) gcc-pie
	@echo "== full in-guest toolchain gate (BIOS, QEMU TCG/KVM)"
	@set -eu; python3 tests/toolchain/guest_toolchain_test.py

# ---- terminal coding agents (Linux ABI) ---------------------------------
# Pinned Node 22, Claude Code (npm cli.js), git/ripgrep, a real PTY and a local
# HTTP/HTTPS endpoint on BIOS and UEFI.  The upstream standalone Bun binaries
# are staged and their exact kernel rejection is recorded; the authenticated
# provider call is skipped without a user API key.  See
# tests/cli-agents/README.md.
test-cli-agents: $(KERNEL_BIN) $(STAGE1) $(STAGE2) $(ESP_IMG) $(HOSTFS_BIN) ffs2-tools
	@echo "== terminal coding agents (Node 22, Claude Code, git, ripgrep, PTY, TLS; BIOS+UEFI)"
	@set -eu; QEMU_SLOTS=1 python3 tests/cli-agents/cli_agents_test.py --firmware both

test-cli-agents-bios: $(KERNEL_BIN) $(STAGE1) $(STAGE2) $(ESP_IMG) $(HOSTFS_BIN) ffs2-tools
	@echo "== terminal coding agents (BIOS)"
	@set -eu; QEMU_SLOTS=1 python3 tests/cli-agents/cli_agents_test.py --firmware bios

test-cli-agents-uefi: $(KERNEL_BIN) $(STAGE1) $(STAGE2) $(ESP_IMG) $(HOSTFS_BIN) ffs2-tools
	@echo "== terminal coding agents (UEFI)"
	@set -eu; QEMU_SLOTS=1 python3 tests/cli-agents/cli_agents_test.py --firmware uefi

toolchain-pkg: $(HOSTFS_BIN) toolchain-image
	@echo "== self-contained .fpkg layers for the in-guest toolchain"
	@set -eu; python3 tools/toolchain/make_pkg.py

# Standalone GCC 13.3.0 FERRPKG2 package: tc/gcc plus the gcc/g++ wrappers,
# installed on top of a split runtime/base that provides tc/sysroot and
# tc/binutils.  Coexists with the split repository above.
toolchain-gcc-pkg: $(HOSTFS_BIN) toolchain-image
	@echo "== standalone GCC 13.3.0 FERRPKG2 package"
	@set -eu; python3 tools/toolchain/make_pkg.py --gcc-only

# The whole staged tree as one FERRPKG2 package (5,624 files, 1,175,632,108
# payload bytes) plus the read-only repository FFS2 and a fresh writable
# target FFS2 used by the single-package gate below.
toolchain-pkg-volumes: $(HOSTFS_BIN) toolchain-image
	@echo "== toolchain .fpkg + repository and fresh target FFS2 volumes"
	@set -eu; python3 tools/toolchain/make_pkg.py --volumes

# Single-package gate: boot with this branch's kernel, install the one
# FERRPKG2 toolchain package into a fresh FFS2 image, verify every installed
# file and compile/run from the installed tree on BIOS and UEFI.  Set
# FERRUM_QEMU_ACCEL=kvm on a host with /dev/kvm; the local-TCG BIOS Clang
# first-load blocker is independent of this package.
test-toolchain-package: $(HOSTFS_BIN) $(KERNEL_BIN) $(STAGE1) $(STAGE2) $(ESP_IMG) toolchain-pkg-volumes
	@echo "== toolchain package install + compile/run gate"
	@set -eu; python3 tools/toolchain/build_image.py --reuse-stage --boot-only
	@set -eu; python3 tests/toolchain/guest_toolchain_test.py --package \
	    --mode both --timeout 1800 --install-timeout 7200
# Boot an empty FFS2 volume, install the package set through the guest
# `pkg` manager, then compile and run GCC C/C++17 and Clang C/C++17 from the
# installed paths.  No host compiler, libc or toolchain path is used at run
# time.  The main gate also covers UEFI; this one proves the packaged path.
test-toolchain-pkg: $(HOSTFS_BIN) $(KERNEL_BIN) $(STAGE1) $(STAGE2) $(ESP_IMG) toolchain-pkg
	@echo "== install the toolchain packages into an empty FFS2 (BIOS)"
	@set -eu; python3 tests/toolchain/pkg_install_test.py

# Full closure gate: install GCC/G++, Clang/LLVM/lld, Rust std, CPython and
# Node from the self-contained `.fpkg` repository into a fresh FFS2 volume,
# then compile and run C11, C++17/STL/exceptions, Rust std, a CPython C
# extension and embedder, a Node N-API addon and native-ABI C/C++/Rust on
# BIOS and UEFI.  UEFI reuses the installed volume and reinstalls the meta
# package through the guest manager.
test-toolchain-guest: $(HOSTFS_BIN) $(KERNEL_BIN) $(STAGE1) $(STAGE2) $(ESP_IMG) toolchain-pkg
	@echo "== full .fpkg toolchain closure (BIOS + UEFI)"
	@set -eu; python3 tests/toolchain/guest_pkg_test.py --mode both

# Everything the toolchain lane claims, in one target: the host SDK gate, the
# guest SDK/full-runtime/TinyCC/Rust-std gates, the staged-volume toolchain
# gate, the packaged split-layer closure and the single-package install gate.
# Each step is also available separately.
test-toolchain-full: test-sdk test-sdk-guest test-sdk-cc test-sdk-full-runtime \
                     test-sdk-rust-std test-toolchain test-toolchain-guest \
                     test-toolchain-package
	@echo
	@echo "toolchain-full: host SDK, native runtime, TinyCC, Rust std, staged"
	@echo "  GCC/Clang/LLVM/Python/Node/Rust, the .fpkg closure and the"
	@echo "  single-package install/verify/compile gate all passed"
# Focused crash/kill proof for SYS_FS_TXN group commit: a hard QEMU kill in
# the middle of a batch must leave the previous superblock selectable and
# strict-fsck clean; task exit and SIGKILL must publish and clear the batch.
test-toolchain-txn: $(HOSTFS_BIN) $(USER_STAMP) $(KERNEL_BIN) $(STAGE1) $(STAGE2) $(ESP_IMG) ffs2-tools
	@echo "== grouped-commit FFS2 transaction crash/kill gate (BIOS)"
	@set -eu; python3 tests/toolchain/ffs2_txn_crash_test.py

test-selftest:
	@echo "== harness selftest (mock guest, no QEMU)"
	@set -eu; python3 tools/test_qemu.py --selftest

# Buddy allocator: orders, reservations, per-CPU cache drain and the matched
# old/new allocator microbenchmark rows.
test-pmm: $(BIOS_IMG) $(HOSTFS_BIN)
	@echo "== PMM buddy allocator self-test"
	@set -eu; python3 tests/pmm/pmm_test.py --image $(BIOS_IMG) \
	    --log $(BUILD)/pmm-test.log

test-pmm-ab: $(BIOS_IMG) $(HOSTFS_BIN)
	@: $${PMM_BASELINE_KERNEL:?set PMM_BASELINE_KERNEL to the baseline build/kernel.bin}
	@echo "== PMM allocator A/B"
	@set -eu; python3 tests/pmm/pmm_ab.py \
	    --candidate-kernel $(KERNEL_BIN) \
	    --baseline-kernel $(PMM_BASELINE_KERNEL) \
	    --attempts $${PMM_AB_ATTEMPTS:-3} \
	    --tag $${PMM_AB_TAG:-buddy-vs-bitmap}

# TCG host time dilation on a busy machine can leave the boot prompt unseen
# for more than the harness's 120 s default; this only lengthens the wait, it
# does not change any expected serial line.
test-bios: $(BIOS_IMG)
	@echo "== BIOS serial test"
	@set -eu; python3 tools/test_qemu.py \
	    --image $(BIOS_IMG) --mode bios \
	    --timeout 300 \
	    --log $(BUILD)/test-bios.log \
	    --screenshot $(BUILD)/test-bios.ppm

test-uefi: $(UEFI_IMG)
	@echo "== UEFI serial test"
	@set -eu; python3 tools/test_qemu.py \
	    --image $(UEFI_IMG) --mode uefi --boot-timeout 300 \
	    --log $(BUILD)/test-uefi.log \
	    --screenshot $(BUILD)/test-uefi.ppm

# Adaptive test farm: probe local/ubuntu/jaguar, score by load/core, KVM and
# learned runtime, and run the target on the least-loaded capable host.
#   make test-farm TARGET=test-bios
#   make test-farm TARGET=test-uefi
#   python3 tools/test_farm.py --list
test-farm:
	@echo "== adaptive test farm"
	@set -eu; python3 tools/test_farm.py --target $(or $(TARGET),test-bios)

# Networking end-to-end: boots with an emulated e1000 on QEMU user networking,
# starts a host HTTP server, and checks net/ping/http/resolve over the serial
# console. TCG is fine; this target never needs KVM.
# Focused regression for the Linux-ABI grouped FFS2 commit (SYS_FS_TXN) and
# the /proc/ffs2stat surface.  Boots one BIOS guest, runs the probe (24 files,
# verifies every byte), a batch left open at exit, and a follow-up batch.
test-fs-txn: $(BIOS_IMG) ffs2-tools hostfs
	@echo "== Linux-ABI grouped FFS2 commit + /proc/ffs2stat (BIOS, TCG)"
	@set -eu; QEMU_SLOTS=1 python3 tests/linux/fs_txn_test.py

test-linux: $(BIOS_IMG) ffs2-tools
	@echo "== Linux x86_64 ABI test (static ET_EXEC + static glibc)"
	@set -eu; python3 tests/linux/syscall_matrix.py --check
	@set -eu; python3 tests/linux/abi_test.py
	@echo "== Linux IPC test (AF_UNIX / memfd / PTY / poll)"
	@set -eu; python3 tests/linux/ipc_test.py

# Real kexec handover + lookup_dcookie/sysfs gate.  Boots the shipped kernel,
# loads a stripped copy of the same ELF through kexec_load and
# kexec_file_load, executes reboot(LINUX_REBOOT_CMD_KEXEC), then requires a
# second boot banner, second `boot complete`, four re-brought-up CPUs, a
# working shell and a clean ACPI shutdown.  Also proves dcookie rename
# resolution (the shell renames the registered path before the lookup).
test-kexec: $(BIOS_IMG) $(FFS2_IMG) $(KERNEL_BIN) ffs2-tools hostfs
	@echo "== kexec handover + lookup_dcookie gate (BIOS, 4 vCPUs)"
	@set -eu; python3 tests/linux/kexec_test.py
# Loadable kernel modules: build the three ET_REL fixture objects, inject them
# and a static Linux-ABI probe into a disposable FFS2 image, then drive
# init_module/finit_module/delete_module against the live kernel.
$(MODULE_BUILD)/%.ko: modules/%.c modules/fmod.h
	@mkdir -p $(MODULE_BUILD)
	$(MODULE_CLANG) $(MODULE_CFLAGS) -c $< -o $@

test-modules: $(BIOS_IMG) $(FFS2_IMG) ffs2-tools hostfs $(MODULE_KOS)
	@echo "== loadable kernel modules (BIOS serial, ELF ET_REL)"
	@set -eu; python3 tests/modules/module_test.py
# Real swap: create/activate an FFS2 swap file, allocate over guest RAM,
# force PAGEOUT and the fault-pressure path, verify every byte after swap-in,
# check cross-process disclosure, /proc/swaps/meminfo/VmSwap, and swapoff.
test-swap: $(KERNEL_BIN) $(STAGE1) $(STAGE2) ffs2-tools hostfs
	@echo "== swap: FFS2 area, reclaim, swap-in, /proc, swapoff (BIOS)"
	@set -eu; python3 tests/swap/swap_test.py

# Focused /proc and /sys live-invariant gate.  The same probe runs inside
# `make test-linux`; this target skips the other ABI probes while iterating.
test-procsys: $(BIOS_IMG) $(UEFI_IMG) $(FFS2_IMG) $(ESP_IMG) ffs2-tools hostfs
	@echo "== /proc and /sys live-invariant gate (BIOS + UEFI, Linux ABI)"
	@set -eu; python3 tests/linux/procsys_gate.py

# Linux ABI matrix: regenerate/check the dispatch table and run the probe that
# gives every live row a semantic exercise.  Asserts the exact
# 386/368/18 counts, zero unprobed live arms, and the 18 ENOSYS rows on both
# firmware modes.
test-abi-matrix: $(BIOS_IMG) $(UEFI_IMG) $(FFS2_IMG) $(ESP_IMG) ffs2-tools hostfs
	@echo "== Linux ABI matrix: 386 table / 368 live / 18 ENOSYS (BIOS + UEFI)"
	@set -eu; python3 tests/linux/abi_matrix_test.py

# Bounded perf_event_open: software counters, groups, inherit, formats,
# enable/disable/reset, exact errors and the no-PMU ENOENT answer on TCG.
test-perf: $(BIOS_IMG) $(UEFI_IMG) $(FFS2_IMG) $(ESP_IMG) ffs2-tools hostfs
	@echo "== perf_event_open counting gate (BIOS + UEFI, Linux ABI)"
	@set -eu; python3 tests/linux/perf_test.py

# Pinned intrusive wait queues: kernel queue selftest plus real PTY/AF_UNIX
# wake, signal-cancel and lost-wakeup boundaries on BIOS and UEFI.
test-waitq: $(BIOS_IMG) $(UEFI_IMG) $(FFS2_IMG) $(ESP_IMG) ffs2-tools hostfs
	@echo "== pinned wait queues: selftest + PTY/AF_UNIX wake/cancel (BIOS + UEFI)"
	@set -eu; python3 tests/waitq/waitq_test.py

# Matched before/after PTY + AF_UNIX wait-queue benchmark in one boot.
bench-ipc-waitq: $(BIOS_IMG) $(FFS2_IMG) hostfs
	@echo "== PTY / AF_UNIX wait-queue benchmark (same boot, QEMU/TCG)"
	@set -eu; python3 tests/perf/ipc_waitq_bench.py --runs 3 --lat 300 --multi 100 --thr 4194304 --tag final

# Focused syscall-next gate: openat2 restrictions, mseal, membarrier,
# fsopen/fsconfig/fsmount/move_mount, file_*attr, listns, fchroot,
# open_tree_attr, the fanotify notification-class probe and the ENOSYS
# classification on BIOS and UEFI.
test-syscall-next: $(BIOS_IMG) $(UEFI_IMG) $(FFS2_IMG) $(ESP_IMG) ffs2-tools hostfs
	@echo "== syscall-next semantics gate (BIOS + UEFI, Linux ABI)"
	@set -eu; python3 tests/linux/syscall_matrix.py --check
	@set -eu; python3 tests/linux/syscall_next_test.py

# Bounded eBPF: array/hash maps, a verifier-checked SOCKET_FILTER program,
# BPF_PROG_TEST_RUN, BPF_OBJ_GET_INFO_BY_FD and a real SO_ATTACH_BPF UDP
# packet verdict (accept/truncate/drop), on BIOS and UEFI.
test-bpf: $(BIOS_IMG) $(UEFI_IMG) $(FFS2_IMG) $(ESP_IMG) ffs2-tools hostfs
	@echo "== eBPF verifier/maps/program/attach gate (BIOS + UEFI, Linux ABI)"
	@set -eu; python3 tests/linux/bpf_test.py

# Protection keys, Landlock, memfd_secret and the LSM attribute syscalls.
# One probe exercises all four in one boot; each facility has its own target so
# a focused iteration does not wait for the others.  BIOS + UEFI.
test-facilities: $(BIOS_IMG) $(UEFI_IMG) $(FFS2_IMG) $(ESP_IMG) ffs2-tools hostfs
	@echo "== pkey/Landlock/memfd_secret/LSM facilities (BIOS + UEFI)"
	@set -eu; python3 tests/linux/facility_test.py --mode both --only all

test-pkeys: $(BIOS_IMG) $(UEFI_IMG) $(FFS2_IMG) $(ESP_IMG) ffs2-tools hostfs
	@echo "== protection keys: alloc/free, PKRU, fork/exec (BIOS + UEFI)"
	@set -eu; python3 tests/linux/facility_test.py --mode both --only pkey

test-landlock: $(BIOS_IMG) $(UEFI_IMG) $(FFS2_IMG) $(ESP_IMG) ffs2-tools hostfs
	@echo "== Landlock rulesets, domains and VFS denial (BIOS + UEFI)"
	@set -eu; python3 tests/linux/facility_test.py --mode both --only landlock

test-secretmem: $(BIOS_IMG) $(UEFI_IMG) $(FFS2_IMG) $(ESP_IMG) ffs2-tools hostfs
	@echo "== memfd_secret pool, mappings, fork/exec (BIOS + UEFI)"
	@set -eu; python3 tests/linux/facility_test.py --mode both --only secretmem

test-lsm: $(BIOS_IMG) $(UEFI_IMG) $(FFS2_IMG) $(ESP_IMG) ffs2-tools hostfs
	@echo "== lsm_* attribute registry semantics (BIOS + UEFI)"
	@set -eu; python3 tests/linux/facility_test.py --mode both --only lsm

# Thread-directed `SECCOMP_RET_TRAP` delivery.  Linux sends the trap with
# `force_sig_info_to_task(..., current, HANDLER_CURRENT)` (`PIDTYPE_PID`), so it
# belongs to the thread that executed the trapped syscall, never to the thread
# group.  A group-queued trap still passes every single-threaded test but can
# run the handler on a sibling (with another thread's siginfo) or strand the
# bit in the group's pending set -- the `pending=0x40000000` state seen in a
# live Firefox run.  The probe passes on real Linux as the host oracle.
test-seccomp-thread: $(BIOS_IMG) $(FFS2_IMG) $(HOSTFS_BIN)
	@echo "== thread-directed SECCOMP_RET_TRAP delivery (BIOS, Linux ABI)"
	@set -eu; python3 tests/linux/seccomp_thread_test.py

# Per-thread blocked signal mask (`rt_sigprocmask`).  A worker's
# `pthread_sigmask(SIG_BLOCK, SIGSYS)` must not disarm the leader's seccomp
# trap handler; Linux keeps `blocked` in `task_struct`, and a group-wide mask
# made Firefox's content process die at the first trapped `openat`.
test-linux-sigmask: $(BIOS_IMG) $(FFS2_IMG) $(HOSTFS_BIN)
	@echo "== per-thread blocked signal mask (BIOS, Linux ABI)"
	@set -eu; python3 tests/linux/sigmask_test.py

# Cross-process shared memory: memfd + SCM_RIGHTS + MAP_SHARED between two
# real processes (fork+exec, separate fd tables and page tables).  This is the
# path Firefox's multi-process compositor uses to hand a content-process frame
# to the UI process; tests/linux/ipc.c only covers it between pthreads that
# share one fd table and address space.  BIOS and UEFI.
test-linux-xproc: $(BIOS_IMG) $(UEFI_IMG) ffs2-tools hostfs
	@echo "== cross-process memfd/SCM_RIGHTS (BIOS + UEFI)"
	@set -eu; python3 tests/linux/xproc_memfd_test.py

# A socketpair end passed parent->forked child with SCM_RIGHTS, then the
# sender closes its copy and the child writes through the received descriptor.
# That is the AudioIPC client/server handoff shape.  The memfd xproc test
# keeps the sender's object alive, so only this probe exercises the socket
# endpoint refcount across the close.
test-linux-xproc-scm: $(BIOS_IMG) ffs2-tools hostfs
	@echo "== cross-process SCM_RIGHTS socket fd (BIOS)"
	@set -eu; python3 tests/linux/xproc_scm_test.py

# Cross-process MAP_SHARED page coherence, in the order a compositor actually
# uses it: the reader maps *before* the writer stores, and the object can grow
# between the two.  `test-linux-xproc` maps only after the other side has
# finished writing, and `tests/linux/ipc.c`'s two views share one address
# space, so neither can see a private-copy mmap.  BIOS + UEFI.
test-linux-shm-xproc: $(BIOS_IMG) $(UEFI_IMG) ffs2-tools hostfs
	@echo "== cross-process MAP_SHARED memfd coherence (BIOS + UEFI)"
	@set -eu; python3 tests/linux/shm_xproc_test.py

# AF_UNIX + epoll edge-trigger wakeups exactly as Gecko's IPC channel registers
# them (EPOLLIN|EPOLLRDHUP|EPOLLET on a SOCK_SEQPACKET pair).  Firefox's content
# process parks on such a registration, so a missed edge looks identical to
# "the parent never sent".  Runs in about a minute on BIOS.
test-linux-ipc-et: $(BIOS_IMG) ffs2-tools hostfs
	@echo "== AF_UNIX + epoll edge-trigger wakeups (BIOS)"
	@set -eu; python3 tests/linux/ipc_et_test.py

# User faults must arrive as Linux signals: #PF -> SIGSEGV, #UD -> SIGILL,
# #DE -> SIGFPE, and a fatal unhandled signal must kill the thread group so
# `wait4` reports WIFSIGNALED.  Without this a multi-threaded process whose
# renderer faults keeps its group leader runnable forever.
test-linux-fault-signal: $(BIOS_IMG) ffs2-tools hostfs
	@echo "== user fault -> Linux signal (#PF/#UD/#DE), thread-group kill (BIOS)"
	@set -eu; python3 tests/linux/fault_signal_test.py

# Bounded userfaultfd missing mode: a handler thread resolves page faults with
# UFFDIO_COPY/ZEROPAGE, a signal interrupts a blocked fault, fork does not
# inherit the registration, mremap moves it and unregister restores demand
# paging.  BIOS + UEFI.
test-uffd: $(BIOS_IMG) $(UEFI_IMG) $(FFS2_IMG) $(ESP_IMG) ffs2-tools hostfs
	@echo "== userfaultfd missing mode COPY/ZEROPAGE/signal (BIOS + UEFI)"
	@set -eu; python3 tests/linux/uffd_test.py

# Focused repeated-read A/B for the RAM-derived page-cache bound.  The same
# static probe runs on this kernel and (via --kernel/--fs) a baseline kernel
# with the old fixed 32 MiB cache; pass-2 misses and wall time are printed.
test-pagecache-bench: $(BIOS_IMG) ffs2-tools $(HOSTFS_BIN)
	@echo "== page-cache repeated-read benchmark (BIOS, TCG)"
	@set -eu; python3 tests/linux/pagecache_bench.py --expect retained

# Focused reproducer for a cache full of clean mapped file pages.  The probe
# touches a file larger than the runtime capacity and then faults a fresh
# MAP_SHARED page; before reverse-map reclaim both faults were SIGSEGV.
# A 512 MiB guest keeps the capacity at 64 MiB, so the TCG scan stays short.
test-pagecache-pressure: $(KERNEL_BIN) $(STAGE1) $(STAGE2) ffs2-tools hostfs
	@echo "== mapped-page page-cache pressure (BIOS)"
	@set -eu; python3 tests/linux/pagecache_pressure_test.py

# ASLR M1: five independent execs per probe shape, plus personality
# ADDR_NO_RANDOMIZE execs that must pin the layout.  Separate from
# test-linux because it injects host ld.so/libc into a scratch FFS2 image.
test-aslr: $(BIOS_IMG) $(HOSTFS_BIN)
	@echo "== Linux ABI ASLR M1 (stack/mmap/PIE/ld.so + ADDR_NO_RANDOMIZE)"
	@set -eu; python3 tests/linux/aslr_test.py

# Real dynamic host bash + real ELF loadable builtins through `enable -f`
# (glibc dlopen/dlsym/dlclose) under the FerrumOS Linux ABI, BIOS and UEFI.
test-bash-plugins: $(BIOS_IMG) $(UEFI_IMG) hostfs
	@echo "== real bash + loadable builtin test (BIOS + UEFI)"
	@set -eu; python3 tests/plugins/plugin_test.py

# Real dynamic host zsh 5.9 + a real gcc-built zsh module loaded by zmodload
# (zsh's own dlopen/dlsym module ABI) under the FerrumOS Linux ABI, BIOS/UEFI.
# Set ZSH_ROOT=<prefix> if zsh + headers are not in /tmp/zshdev/root or /.
test-zsh-module: $(BIOS_IMG) $(UEFI_IMG) hostfs
	@echo "== real zsh 5.9 + zsh module test (BIOS + UEFI)"
	@set -eu; python3 tests/zsh/zsh_test.py

# POSIX controlling terminal + job control (setsid/TIOCSCTTY, fg pgrp,
# SIGTTIN/SIGTTOU/SIGINT/SIGTSTP/SIGCONT, WUNTRACED/WCONTINUED, hangup).
test-ptyjob: $(BIOS_IMG) hostfs
	@echo "== Linux controlling-terminal / job-control probe (PTY, BIOS)"
	@set -eu; python3 tests/linux/pty_job_test.py

# Native controlling terminal + termios + job control (the native syscall
# table's ioctl/setsid/sigaction/wait-status surface), BIOS and UEFI.
test-nativepty: $(BIOS_IMG) $(UEFI_IMG)
	@echo "== native PTY / termios / job control (BIOS + UEFI)"
	@set -eu; python3 tests/nativepty/nativepty_test.py

# Interactive `dash -i` on a PTY: prompt, `sleep 30 &`, jobs, kill %1, exit.
test-dash-job: $(BIOS_IMG) hostfs
	@echo "== interactive dash job control on a PTY (BIOS)"
	@set -eu; python3 tests/linux/dash_job_test.py

# Synthetic /dev devtmpfs + Linux evdev input.  Uses q35 + virtio-tablet-pci
# and drives QMP input-send-event; the probe lives on FerrumFS, not initrd.
test-evdev: $(BIOS_IMG) hostfs
	@echo "== devtmpfs + evdev input test (q35, virtio-tablet, QMP)"
	@set -eu; python3 tests/linux/evdev_test.py

# virtio-gpu KMS M1: /dev/dri/card0, raw DRM ioctls, dumb-buffer mmap and a
# DIRTYFB/PAGE_FLIP commit verified by a QMP screendump.  A second boot without
# the device proves the VBE console path is untouched.
test-nativeapi: $(BIOS_IMG) $(UEFI_IMG)
	@echo "== native file API (BIOS + UEFI)"
	@set -eu; python3 tests/nativeapi/native_file_test.py

# Native IPC/device ABI: AF_UNIX + SCM_RIGHTS, memfd MAP_SHARED, evdev/DRM/PTY
# open+ioctl+poll, all through int 0x80 / native syscall (abi=0).
test-fonts:
	@python3 tests/fonts/font_test.py

test-nativeabi: $(BIOS_IMG) $(UEFI_IMG)
	@echo "== native IPC/device ABI (BIOS + UEFI)"
	@set -eu; python3 tests/nativeabi/nativeabi_test.py

# Native dynamic linking: static-PIE kernel relocation, ET_DYN+PT_INTERP with
# a native shared object, eager/lazy binding, auxv/TLS, dynamic exec and
# malformed-image rejection (BIOS + UEFI).
test-nativedyn: $(BIOS_IMG) $(UEFI_IMG)
	@echo "== native dynamic linking (BIOS + UEFI)"
	@set -eu; python3 tests/nativeabi/nativedyn_test.py --uefi

# Native fork + native threads: COW address-space clone, shared-mm threads,
# per-thread TLS/FS base, join/detach and fork/thread benchmarks.
test-nativefork: $(BIOS_IMG) $(UEFI_IMG)
	@echo "== native fork/threads (BIOS + UEFI)"
	@set -eu; python3 tests/nativeabi/nativefork_test.py

# Native in-place SYS_EXEC: failure atomicity, argv/envp, fd CLOEXEC handling.
test-exec: $(BIOS_IMG) $(UEFI_IMG)
	@echo "== native in-place exec (BIOS + UEFI)"
	@set -eu; python3 tests/exec/exec_test.py

# Native parent -> Linux ABI child bridge: static glibc, static fixture,
# dynamic dash through ld.so, explicit stdio pipes, wait and kill.
test-native-linux: $(BIOS_IMG) $(UEFI_IMG) $(HOSTFS_BIN)
	@echo "== native -> Linux spawn bridge (BIOS + UEFI)"
	@set -eu; python3 tests/exec/native_linux_test.py

test-drm: $(BIOS_IMG) hostfs
	@echo "== DRM/KMS M1 test (q35, virtio-gpu-pci, master/auth, planes, QMP)"
	@set -eu; python3 tests/drm/drm_test.py

# GPU M1: raw feature/capset probe, software GBM-like GEM allocator, and a
# virgl 3D clear + fenced SUBMIT_3D + TRANSFER_FROM_HOST_3D pixel readback when
# the host can start virtio-gpu-gl-pci (Xvfb + Mesa software GL).  Also covers
# the 2D-only and no-GPU fallbacks, plus a UEFI software smoke boot.
test-gpu: $(BIOS_IMG) hostfs
	@echo "== GPU/software-GBM/virgl M1 test (q35, virtio-gpu[-gl]-pci, QMP)"
	@set -eu; python3 tests/gpu/gpu_test.py

# Intel HDA playback: codec CORB/RIRB enumeration, one 48 kHz S16LE stereo
# stream, the bounded software mixer and /dev/audio + /dev/audioctl through the
# native ABI.  QEMU's WAV backend is the independent capture oracle: three
# simultaneous clients, pan/mute/master controls, 44.1 kHz mono conversion,
# underrun and clean close.  A second boot proves both nodes disappear when the
# controller is absent.
test-audio: $(BIOS_IMG)
	@echo "== Intel HDA software-mixer test (q35, intel-hda, WAV capture)"
	@set -eu; python3 tests/audio/audio_test.py

# ALSA UAPI + real libasound: /dev/snd/controlC0, pcmC0D0p and timer, a
# dynamically linked Linux probe against the host libasound.so.2, PCM writes
# into the HDA DMA engine, a volume-control amplitude check and a native
# /dev/audio mixer hand-back.  QEMU's WAV backend is the capture oracle.
test-audio-alsa: $(BIOS_IMG) hostfs
	@echo "== ALSA /dev/snd + libasound playback test (q35, intel-hda, WAV capture)"
	@set -eu; python3 tests/audio/alsa_test.py

# ALSA mmap PCM: a dynamically linked libasound client negotiates
# SND_PCM_ACCESS_MMAP_INTERLEAVED, maps the kernel DMA ring plus the status and
# control pages, writes the tone straight into the shared ring (zero copy) and
# gains appl_ptr through the control page.  The QEMU WAV capture proves the
# mapped ring actually reaches the HDA engine at the right frequency.
test-audio-mmap: $(BIOS_IMG) hostfs
	@echo "== ALSA mmap PCM + real libasound test (q35, intel-hda, WAV capture)"
	@set -eu; python3 tests/audio/mmap_test.py

# Unprivileged desktop audio: boot the DM, authenticate `ferrum` through PAM
# and logind, and run /bin/audiosession as uid 1000.  The gate proves
# /dev/snd/* + /dev/audio are root-owned 0666, opens them unprivileged, checks
# an honest second-PCM-open EBUSY, then plays through real libpulse and real
# libasound against QEMU's WAV capture.  Capture is the sink-monitor loopback,
# never an ADC/microphone; no physical-hardware claim.
test-audio-session: $(BIOS_IMG) $(HOSTFS_BIN) $(PAM_STAMP) $(DM_STAMP)
	@echo "== unprivileged DM session audio (uid 1000, libpulse + libasound, WAV)"
	@set -eu; python3 tests/audio/session_test.py

# PulseAudio native protocol: native /bin/pulseaudio over AF_UNIX, a real
# dynamically linked Linux client against the host libpulse.so.0, the in-tree
# bounded libpulse subset, and QEMU WAV frequency/volume/mute/resample checks.
test-pulse: $(BIOS_IMG) $(UEFI_IMG) hostfs
	@echo "== PulseAudio native protocol + libpulse test (q35, intel-hda, WAV capture)"
	@set -eu; python3 tests/pulse/pulse_test.py

test-wayland: $(BIOS_IMG) $(WAYLAND_ELF) $(WL_CLIENT_ELF) $(HOSTFS_BIN)
	@echo "== minimal wl_shm Wayland compositor (q35, virtio-gpu-pci, QMP)"
	@set -eu; python3 tests/wayland/wayland_test.py

# Native mmap arena: fill the 32 MiB - 4 KiB window, munmap everything, fill
# again, then a mixed-size hole-reuse pattern.  Fails on a one-way bump
# pointer; `--kernel K --expect fail` runs the same probe against a baseline.
test-mmap-arena: $(BIOS_IMG) $(HOSTFS_BIN) $(MMAPARENA_ELF)
	@echo "== native mmap arena reclaim + refill (BIOS)"
	@set -eu; python3 tests/mm/arena_test.py

test-libwayland: $(BIOS_IMG) $(FFS2_IMG) $(WAYLAND_ELF) $(HOSTFS_BIN)
	@echo "== real libwayland-client wl_shm test (G7 M1, q35, virtio-gpu, QMP)"
	@set -eu; python3 tests/wayland/libwayland_test.py

# Native-ABI compositor: int 0x80 AF_UNIX/SCM_RIGHTS/memfd/mmap_fd/DRM/evdev/poll
# serving both a native Rust wire client and the real libwayland-client, plus
# the no-DRM headless fallback.  BIOS only (q35, virtio-gpu, virtio-tablet).
test-wayland-native: $(BIOS_IMG) $(FFS2_IMG) $(WAYLAND_NATIVE_ELF) $(WL_NATIVE_CLIENT_ELF) $(WL_CLIENT_ELF) $(HOSTFS_BIN)
	@echo "== native ABI wl_shm Wayland compositor (q35, virtio-gpu, QMP)"
	@set -eu; python3 tests/wayland/native_test.py

# X11/Xwayland M1: the real Ubuntu 24.04 Xwayland 24.1.6 runs through the
# Linux ABI in rootless mode against the shipped Linux-ABI compositor, with
# the xwayland_shell_v1 role, a minimal X11 redirect WM and two real Xlib
# clients (a deterministic quadrant probe and xeyes).  QMP pixels prove
# drawing, key delivery and click-to-raise.  The pinned Xwayland/lib packages
# are fetched explicitly by `make x11-artifacts` (see compat/x11/README.md).
test-x11: $(BIOS_IMG) $(FFS2_IMG) $(WAYLAND_ELF) $(HOSTFS_BIN)
	@echo "== X11/Xwayland rootless on the native compositor (q35, virtio-gpu, QMP)"
	@set -eu; QEMU_SLOTS=1 python3 tests/x11/x11_test.py

# X11 applications gate: three simultaneous packaged xev client processes
# plus xdpyinfo/setxkbmap/xprop/xwininfo/xlsclients/xinput/glxinfo on
# rootless Xwayland, with QMP pixels/input, XI2 raw events, MIT-SHM, XTEST,
# selections, an override-redirect popup, a ConfigureRequest resize, EWMH
# and clean exit.  xterm/xclock/xeyes/xcalc/xlogo are staged but not
# gate-required: their Xt/openIm/fontset startup can stall under rootless
# TCG.  The BIOS gate is not green yet: the X11 WM aborts with libxcb's
# xcb_xlib_threads_sequence_lost assertion after the clients map, before the
# ConfigureRequest/popup step.
# GPU=auto selects the virgl GLX/DRI3 path when the host probe passes;
# FERRUM_X11_GPU=require turns a non-virgl renderer into a failure.
test-x11-apps: $(BIOS_IMG) $(UEFI_IMG) $(FFS2_IMG) $(ESP_IMG) \
               $(WAYLAND_ELF) $(WAYLAND_NATIVE_ELF) $(HOSTFS_BIN)
	@echo "== X11 applications: real packaged clients on Xwayland (BIOS+UEFI, QMP)"
	@set -eu; \
	  if [ ! -d compat/x11/cache/root ]; then bash compat/x11/fetch.sh; fi; \
	  QEMU_SLOTS=1 python3 tests/x11/x11_apps_test.py

# Fetch (pinned SHA-256) and stage the Xwayland/X11 runtime closure, then
# build the small X11 fixtures.  The fetch must precede --build-only: a cold
# cache has no compat/x11/cache/root, and the build-only path refuses to stage
# without it.  stage.py also needs the native compositor, so build it first.
x11-artifacts: $(WAYLAND_ELF)
	@set -eu; bash compat/x11/fetch.sh
	@set -eu; python3 tests/x11/x11_test.py --build-only

# Session launcher + .fpkg DE packages: installs the real Sway/GTK session
# from the local repository, starts it through the session launcher, and
# proves input/pixels.  The runtime closure is large, so the package
# transactions run separately (see tests/desktop/de_session_test.py).
$(BUILD)/de-session-client: tests/desktop/de_session_client.c
	@echo "  gcc de-session-client"
	@set -eu; gcc -O2 -Wall -Wextra $$(pkg-config --cflags gtk+-3.0) \
	    $< -o $@ $$(pkg-config --libs gtk+-3.0)

test-de: $(BIOS_IMG) $(FFS2_IMG) $(KERNEL_BIN) $(WAYLAND_NATIVE_ELF) $(HOSTFS_BIN) $(BUILD)/de-session-client
	@echo "== session launcher, .fpkg DE packages, Sway + GTK3 session (BIOS)"
	@set -eu; python3 tests/desktop/de_session_test.py

# Fetch/build the pinned Hyprland 0.42 + Aquamarine 0.2 source closure with
# the FerrumOS wl_shm backend patch, install it into build/hyprland-root and
# stage the Mesa softpipe runtime.  The gate itself only consumes the prefix.
hyprland-stage:
	@set -eu; tests/desktop/hyprland/build.sh

# Real Hyprland session: .fpkg install from the local repo, DM-facing
# ferrum-session, nested Aquamarine WAYLAND-1 output on the native wl_shm
# compositor, QMP pixels/input and clean exit.
test-de-hyprland: $(STAGE1) $(STAGE2) $(FFS2_IMG) $(KERNEL_BIN) $(WAYLAND_NATIVE_ELF) $(HOSTFS_BIN) hyprland-stage
	@echo "== Hyprland + Aquamarine nested session, .fpkg + QMP (BIOS, TCG)"
	@set -eu; python3 tests/desktop/de_hyprland_test.py

# Opt-in tiling M1: --tiling master/stack layout, gaps/borders, focus/raise,
# layout and floating move/resize, two workspaces, floating toggle and
# maximize/fullscreen configure/ack, including the initrd browser toplevel.
# The default compositor mode remains floating and is covered by the gates
# above.  BIOS only (q35, virtio-gpu, virtio-tablet, QMP).
test-wayland-tiling: $(BIOS_IMG) $(FFS2_IMG) $(WAYLAND_NATIVE_ELF) $(WL_CLIENT_ELF) $(USER_STAMP) $(HOSTFS_BIN)
	@echo "== opt-in Wayland tiling M1 (q35, virtio-gpu, QMP)"
	@set -eu; python3 tests/wayland/tiling_test.py

# Native desktop theme: the same compositor plus the freestanding
# toolkit/shell client and the default Ferrum Nocturne theme.  QMP pixels
# prove palette, rounded ARGB chrome, workspace pills, launcher/dock, focus,
# drag and close; a no-DRM boot proves the fallback.
test-desktop: $(BIOS_IMG) $(FFS2_IMG) $(WAYLAND_NATIVE_ELF) $(WL_DESKTOP_ELF) $(HOSTFS_BIN)
	@echo "== native desktop: Ferrum Nocturne shell + xdg compositor (q35, virtio-gpu, QMP)"
	@set -eu; python3 tests/desktop/desktop_test.py

# The user's headline path: boot the shipped image to a text console, type
# `gui`, and get the desktop on the screen.  test-desktop spawns the pair from
# /disk/bin with a virtio-gpu; this gate uses the unmodified shipped image and
# the default `make run` machine (firmware VGA, no virtio-gpu), so it covers the
# firmware-framebuffer scanout and the shell command itself.  Run it after any
# change to shell.rs start_gui, the compositor scanout, or the initrd GUI set.
test-gui-shell: $(BIOS_IMG)
	@echo "== gui from a CLI-only boot: compositor + desktop + QMP pixels (BIOS, no virtio-gpu)"
	@set -eu; python3 tests/desktop/gui_shell_test.py

# Console -> DRM handoff: with `-vga none -device virtio-gpu-pci` the kernel
# text console renders into a DRM dumb buffer, so boot text and the shell
# prompt are visible before `gui`; `gui` then hands that same scanout to the
# compositor and Meta+Q returns it to the console.  A `-vga std` boot proves
# the firmware framebuffer path is unchanged.
test-console-drm: $(BIOS_IMG) $(FFS2_IMG) $(WAYLAND_NATIVE_ELF) $(WL_DESKTOP_ELF) $(HOSTFS_BIN)
	@echo "== console -> DRM handoff (q35, -vga none, virtio-gpu, QMP)"
	@set -eu; python3 tests/desktop/console_drm_test.py

# Settings/panel uptime measurement: decode the panel `UP` chip and the
# Settings System `Uptime` row from QMP pixels and compare both against the
# kernel's own clock sampled before and after the desktop, so the check does
# not confuse guest PIT uptime with host wall time under TCG.
test-uptime: $(BIOS_IMG) $(FFS2_IMG) $(WAYLAND_NATIVE_ELF) $(WL_DESKTOP_ELF) $(HOSTFS_BIN)
	@echo "== desktop uptime (panel + Settings) vs kernel clock (q35, QMP)"
	@set -eu; python3 tests/desktop/uptime_test.py

# Launcher-cycle regression: 20 open/close cycles plus 10 Clock and 10
# Terminal create/destroy cycles must leave the native mmap arena bounded, keep
# the desktop alive and produce no wl_display.error.  Fails on the one-way
# arena (fourth open -> SHM_INVALID_FD, desktop exit 1).
test-launcher-cycles: $(BIOS_IMG) $(FFS2_IMG) $(WAYLAND_NATIVE_ELF) $(WL_DESKTOP_ELF) $(HOSTFS_BIN)
	@echo "== native desktop launcher-cycle arena regression (q35, virtio-gpu, QMP)"
	@set -eu; python3 tests/desktop/launcher_cycles_test.py --cycles 20

# Native Settings window: Super+, and the launcher tile, four panes, bounded
# field editing, runtime-before-store Apply through SYS_NETCTL/SYS_HOSTNAME,
# rejection without store mutation, Revert, a live palette swap and clean
# close, proved by serial markers, QMP input and QMP pixels.
test-settings-gui: $(BIOS_IMG) $(FFS2_IMG) $(WAYLAND_NATIVE_ELF) $(WL_DESKTOP_ELF) $(HOSTFS_BIN)
	@echo "== native Settings GUI: store/ABI, fields, Apply/Revert, palette (q35, QMP)"
	@set -eu; python3 tests/desktop/settings_gui_test.py

# Native browser as an external xdg_toplevel launched from the desktop
# launcher: wl_shm map/configure/resize, pointer/keyboard/wheel input, close
# and child reap.  QMP pixels are required; a log-only map is not evidence.
test-browser-desktop: $(BIOS_IMG) $(FFS2_IMG) $(WAYLAND_NATIVE_ELF) $(WL_DESKTOP_ELF) $(USER_STAMP) $(HOSTFS_BIN)
	@echo "== native browser Wayland toplevel from the desktop (q35, virtio-gpu, QMP)"
	@set -eu; python3 tests/desktop/browser_test.py

# Bounded Wayland text clipboard M1: two-client ownership handoff/cancellation,
# native desktop Notes Ctrl+A/C/V through the compositor, and independent
# Linux-ABI readers/owners against the native compositor.
# Desktop protocol surface: two outputs (DRM + synthetic --output),
# zxdg_output_v1, fractional scale, wlr-layer-shell v5 with exclusive zones
# and keyboard interactivity, xdg-decoration fallback, xdg-activation,
# relative pointer, pointer constraints, tablet-v2 honesty, primary
# selection with a real pipe payload, ext-data-control, xdg-foreign,
# idle-inhibit, gamma-control failure and the per-output DRM
# page-flip frame clock with damage accounting.  BIOS only
# (q35, virtio-gpu, QMP).
test-wayland-desktop: $(BIOS_IMG) $(FFS2_IMG) $(WAYLAND_NATIVE_ELF) $(WL_CLIENT_ELF) $(HOSTFS_BIN)
	@echo "== Wayland desktop protocols + multi-output + frame clock (q35, QMP)"
	@set -eu; QEMU_SLOTS=1 python3 tests/wayland/desktop_test.py

test-wayland-clipboard: $(BIOS_IMG) $(FFS2_IMG) $(WAYLAND_NATIVE_ELF) $(WL_DESKTOP_ELF) $(WL_CLIENT_ELF) $(HOSTFS_BIN)
	@echo "== Wayland clipboard/data-device M1 (q35, virtio-gpu, QMP)"
	@set -eu; python3 tests/wayland/clipboard_test.py

# All-in-one full desktop product image: base + combined desktop/Firefox
# payload + the real desktop packages (SDDM/GDM, Sway/GTK, Hyprland, GNOME,
# Plasma, QuickShell/end-4) + Mesa + X11 helpers, with SDDM autostart.  The
# prerequisites are heavy lane artifacts documented in docs/PACKAGING.md 6.0;
# tools/full_image.py prints the missing input path if one is absent.
full-image:
	@echo "== all-in-one full desktop image (SDDM + all sessions + Firefox)"
	@python3 tools/full_image.py

test-full-image: $(BIOS_IMG) $(FFS2_IMG) $(HOSTFS_BIN) $(FFS2_TOOLS_STAMP)
	@echo "== full-image SDDM autostart -> session list -> PAM login smoke (BIOS/QMP)"
	@test -f build/ferrum-full-bios.img || { echo "missing build/ferrum-full-bios.img; run make full-image" >&2; exit 1; }
	@set -eu; python3 tests/desktop/full_image_test.py

$(WL_DESKTOP_ELF): $(WL_DESKTOP_SRCS)
	@./user/desktop/build.sh
	@touch $@

# Requires host libgtk-3-dev + libgtk-4-dev + pkg-config + xkb-data.
# Runs GTK3 and GTK4 against the shipped compositor on BIOS and UEFI.  The
# optional host baseline runs only where the compositor's absolute
# /disk/share/xkb/us.xkb keymap exists and the host DRM node is not writable;
# otherwise it is skipped with a reason.  The kernel brk/ld.so guard is real,
# so no malloc workaround is used.
test-gtk: $(BIOS_IMG) $(UEFI_IMG) $(FFS2_IMG) $(ESP_IMG) $(WAYLAND_ELF) $(HOSTFS_BIN)
	@echo "== GTK3/GTK4 on the Linux ABI against the shipped compositor (BIOS/UEFI, QMP)"
	@set -eu; python3 tests/gtk/gtk_test.py

$(WAYLAND_STAMP): $(WAYLAND_SRCS)
	@mkdir -p $(BUILD)
	@./user/wayland/build.sh
	@touch $@

$(WAYLAND_ELF) $(WL_CLIENT_ELF) $(WAYLAND_NATIVE_ELF) $(WL_NATIVE_CLIENT_ELF): $(WAYLAND_STAMP)
	@test -f $@

# Native D-Bus M1 broker, CLI, demo service and protocol selftest.
test-dbus: $(BIOS_IMG) $(FFS2_IMG) $(DBUSD_ELF) $(DBUS_ELF) $(DBUS_DEMO_ELF) $(DBUS_SELFTEST_ELF) $(HOSTFS_BIN)
	@echo "== native D-Bus M1 (q35, BIOS + UEFI serial)"
	@set -eu; python3 tests/dbus/dbus_test.py

# Full D-Bus environment: the real libdbus-1.so client through the Linux ABI,
# native clients, .service activation, Properties/ObjectManager and the
# notification service.  BIOS + TCG; the guest does every protocol step.
test-dbus-full: $(BIOS_IMG) $(FFS2_IMG) $(DBUSD_ELF) $(DBUS_ELF) $(HOSTFS_BIN)
	@echo "== full D-Bus environment (BIOS, libdbus-1, activation, notifications)"
	@set -eu; QEMU_SLOTS=1 python3 tests/dbus/dbus_full_test.py

# Desktop-facing services: session + system buses, .busconfig policy,
# .service activation, a real GDBus client, login1/network/settings.
test-dbus-services: $(BIOS_IMG) $(FFS2_IMG) $(DBUSD_ELF) $(DBUS_ELF) \
                    $(DBUS_TEST_SERVICE_ELF) $(HOSTFS_BIN)
	@echo "== desktop D-Bus services (BIOS, q35, TCG)"
	@set -eu; QEMU_SLOTS=1 python3 tests/dbus/dbus_services_test.py

# Real gdbus broker gate: host gdbus + its .so closure through the Linux ABI,
# a real GLib/GDBus service activated on first call, call/introspect/monitor.
test-dbus-glib: $(BIOS_IMG) $(FFS2_IMG) $(DBUSD_ELF) $(DBUS_ELF) $(HOSTFS_BIN)
	@echo "== real gdbus broker gate (BIOS, q35, TCG)"
	@set -eu; QEMU_SLOTS=1 python3 tests/dbus/dbus_glib_test.py

# GNOME/Hyprland system-service closure: NetworkManager, UPower, Accounts,
# PolicyKit1, ColorManager and the session Settings/NetworkMonitor portal.
test-dbus-desktop: $(BIOS_IMG) $(UEFI_IMG) $(FFS2_IMG) $(DBUSD_ELF) $(DBUS_ELF) \
                    $(USER_STAMP) $(HOSTFS_BIN)
	@echo "== desktop D-Bus system services (BIOS + UEFI, q35, TCG)"
	@set -eu; QEMU_SLOTS=1 python3 tests/dbus/dbus_desktop_services_test.py

$(DBUS_STAMP): $(DBUS_SRCS)
	@mkdir -p $(BUILD)
	@./user/dbus/build.sh
	@touch $@

$(DBUSD_ELF) $(DBUS_ELF) $(DBUS_DEMO_ELF) $(DBUS_SELFTEST_ELF) $(DBUS_TEST_SERVICE_ELF): $(DBUS_STAMP)
	@test -f $@

test-threads: $(BIOS_IMG)
	@echo "== Linux pthreads test (clone/futex/TLS, glibc)"
	@set -eu; python3 tests/linux/threads_test.py

test-security: $(BIOS_IMG) $(HOSTFS_BIN)
	@echo "== security regression (K-01..K-04, BIOS, TCG)"
	@set -eu; python3 tests/security/security_test.py

# Auth storage lives on the writable FFS2 partition (/disk/etc/shadow), so
# both firmware images are exercised, not only BIOS.
$(PAM_STAMP): user/pam/build.sh $(wildcard user/pam/*.rs) \
              $(wildcard user/pam/modules/*.rs) user/pam/types.rs \
              user/pam/include/security/pam_appl.h tests/pam/pam_client.c \
              user/userlib.rs user/native_ld/lib.ld user/validate.sh
	@echo "[pam] libpam.so.0 + 16 modules + C client"
	@set -eu; user/pam/build.sh
	@touch $@

# Depend on the wayland stamp instead of re-running user/wayland/build.sh
# here. Both rules used to invoke it, so a parallel `make -jN` ran two copies
# concurrently over the same output files (a build race only visible with -j).
$(DM_STAMP): user/dm/build.sh $(wildcard user/dm/*.rs) $(PAM_STAMP) \
             $(WAYLAND_STAMP) \
             $(wildcard user/desktop/*.rs) \
             $(wildcard user/dbus/*.rs) user/userlib.rs user/validate.sh \
             kernel/src/font.rs user/desktop/build.sh \
             user/dbus/build.sh
	@echo "[dm] greeter + ferrum-session + dm-auth + dm"
	@set -eu; user/desktop/build.sh
	@set -eu; user/dbus/build.sh
	@set -eu; user/dm/build.sh
	@touch $@

test-pam: $(BIOS_IMG) $(HOSTFS_BIN) $(PAM_STAMP)
	@echo "== libpam.so.0 + 16 modules + real C client (BIOS, stack/session/lockout)"
	@set -eu; python3 tests/auth/pam_test.py

# Focused full-session gate: host ABI audit, the real dynamically linked C
# client against the GNOME-shaped gdm-password stack, and the real display
# manager, on both firmware targets.
test-pam-session: $(BIOS_IMG) $(UEFI_IMG) $(HOSTFS_BIN) $(PAM_STAMP) $(DM_STAMP)
	@echo "== PAM ABI + real C client + real DM + logind + password change (BIOS + UEFI)"
	@set -eu; python3 tests/pam/pam_session_test.py

# Module-policy gate: pam_access/pam_time/pam_group/pam_mkhomedir/pam_faildelay
# and pam_unix remember=N, through the real dynamically linked C client and
# the real kernel credential ABI.  One boot per firmware target (no DM), so it
# complements test-pam-session without duplicating its cost.
test-pam-maturity: $(BIOS_IMG) $(UEFI_IMG) $(HOSTFS_BIN) $(PAM_STAMP) $(DM_STAMP)
	@echo "== PAM module policy: access/time/group/mkhomedir/faillock/remember (BIOS + UEFI)"
	@set -eu; python3 tests/pam/pam_maturity_test.py --mode both

test-dm: $(BIOS_IMG) $(HOSTFS_BIN) $(PAM_STAMP) $(DM_STAMP)
	@echo "== graphical display manager: boot greeter -> PAM -> desktop -> loginctl -> logout (BIOS, QMP)"
	@set -eu; python3 tests/desktop/dm_test.py

# Installable-session gate: build the real ferrum-hyprland .fpkg closure,
# install it with the guest pkg manager into a fresh FFS2 image, then drive
# the DM (PAM -> logind -> installed Hyprland -> logout -> greeter -> poweroff)
# with QMP input and pixels.  This is not GDM/SDDM source compatibility and
# not GPU/DRM scanout; see docs/DESKTOP.md.
test-dm-hyprland: $(BIOS_IMG) $(FFS2_IMG) $(KERNEL_BIN) $(HOSTFS_BIN) \
                  $(PAM_STAMP) $(DM_STAMP) $(USER_STAMP) \
                  $(WAYLAND_NATIVE_ELF) $(BUILD)/de-session-client hyprland-stage
	@echo "== DM -> installed ferrum-hyprland .fpkg -> PAM/logind -> Hyprland -> logout -> poweroff (BIOS, QMP)"
	@set -eu; python3 tests/desktop/dm_hyprland_test.py

# QuickShell + end-4 (dots-hyprland illogical-impulse) closure lane.
#
# quickshell-stage acquires/builds the pinned Qt 6.9.3 + QuickShell 0.3.2
# host products (tests/desktop/quickshell/build.sh).  The gate packages the
# closure with tools/mkpkg.py --format 2, installs it with the guest `pkg`
# manager, and proves the layer-shell panels and QMP pixels on the real
# native compositor.  The adapted end-4 tree is committed under
# system/end4/ (tests/desktop/end4_adapt.py is the one-time generator), so
# packaging needs no upstream checkout.
#
# This is the standalone-compositor proof.  The installed-session variant
# would need the DM/Hyprland lane to boot into the packaged end4.desktop;
# that gate does not exist yet and no `test-dm-quickshell` target is claimed.
quickshell-stage:
	@set -eu; tests/desktop/quickshell/build.sh

quickshell-packages: quickshell-stage
	@echo "[qs] package the Qt 6.9.3 + QuickShell + end-4 closure"
	@set -eu; python3 tests/desktop/quickshell_pkg.py --out build/quickshell-packages

test-quickshell: $(BIOS_IMG) $(FFS2_IMG) $(KERNEL_BIN) $(HOSTFS_BIN) \
                 $(USER_STAMP) $(WAYLAND_NATIVE_ELF) quickshell-packages
	@echo "== QuickShell layer-shell panels + end-4 on the native compositor (BIOS, QMP)"
	@set -eu; python3 tests/desktop/quickshell_test.py

# Installable Sway session gate: build the real ferrum-sway .fpkg closure
# (Sway 1.9/wlroots, swaybg wallpaper, GTK session shell, runtime), install
# it with the guest pkg manager into a fresh FFS2 image, reboot, and drive
# the DM (PAM -> logind -> installed Sway -> logout -> greeter -> poweroff)
# with QMP input and pixels.  Sway uses wlroots' pixman software renderer,
# so unlike the Hyprland lane the whole closure is package-installed.
test-dm-sway: $(BIOS_IMG) $(FFS2_IMG) $(KERNEL_BIN) $(HOSTFS_BIN) \
              $(PAM_STAMP) $(DM_STAMP) $(USER_STAMP) \
              $(WAYLAND_NATIVE_ELF) $(BUILD)/de-session-client
	@echo "== DM -> installed ferrum-sway .fpkg -> PAM/logind -> Sway/GTK -> logout -> poweroff (BIOS, QMP)"
	@set -eu; python3 tests/desktop/dm_sway_test.py

# Installable GNOME session gate: build the real `ferrum-gnome-46.2` v2
# .fpkg closure (GNOME Shell/Mutter/GJS, Xwayland, Mesa virgl/softpipe) and
# install it with the guest pkg manager into a fresh 1280 MiB FFS2 image.
# Then boot the DM, log in as uid 1000 through PAM/logind, select the
# installed gnome.desktop, prove virgl + QMP desktop pixels + input, log out
# to a repainted greeter, run pkg verify, power off through logind and fsck
# the image.  This uses the existing DM/PAM/logind/session architecture; it
# is not GDM, gnome-session or GNOME OS parity.  See docs/DESKTOP.md.
# The desktop-use coverage (overview/app grid/window management/Settings/
# Shell D-Bus/notifications/lock/inhibit) lives in tests/desktop/gnome_use.py
# and runs inside this same installable-session gate.
test-dm-gnome: $(BIOS_IMG) $(KERNEL_BIN) $(HOSTFS_BIN) ffs2-tools \
               $(AUTH_ETC_STAMP) $(PAM_STAMP) $(DM_STAMP) $(USER_STAMP) \
               $(WAYLAND_NATIVE_ELF) $(BUILD)/de-session-client
	@echo "== DM -> installed ferrum-gnome .fpkg -> PAM/logind -> GNOME 46 virgl -> desktop use -> logout -> poweroff (BIOS, QMP)"
	@set -eu; QEMU_SLOTS=1 python3 tests/desktop/dm_gnome_test.py --gpu require --evidence build/dm-gnome-evidence

# Installable Plasma session gate: build the real `ferrum-plasma*` v2 .fpkg
# closure (Plasma 5.27.12 / KWin 5.27.11 / KF5 5.115 / Qt 5.15.13), install
# it with the guest pkg manager into a fresh 1280 MiB FFS2 image, reboot, and
# drive the DM (PAM -> logind -> installed plasma.desktop -> KWin Wayland
# nested on the native wl_shm parent with QPainter compositing -> plasmashell
# -> a real konsole window -> logout -> painted greeter -> logind poweroff).
# This is not Plasma 6/Qt6/KF6, not a DRM/GBM/EGL KWin backend, not libinput
# seat integration, not plasma_session/ksmserver and not GDM/SDDM parity.
# See docs/DESKTOP.md.
test-dm-plasma: $(BIOS_IMG) $(KERNEL_BIN) $(HOSTFS_BIN) ffs2-tools \
                $(AUTH_ETC_STAMP) $(PAM_STAMP) $(DM_STAMP) $(USER_STAMP) \
                $(WAYLAND_NATIVE_ELF) $(BUILD)/de-launch
	@echo "== DM -> installed ferrum-plasma .fpkg -> PAM/logind -> Plasma 5.27 (KWin nested) -> logout -> poweroff (BIOS, QMP)"
	@set -eu; QEMU_SLOTS=1 python3 tests/desktop/dm_plasma_test.py --evidence build/dm-plasma-evidence

$(BUILD)/de-launch: tests/desktop/de_launch.c
	@set -eu; gcc -O2 -Wall -Wextra -static -no-pie $< -o $@

# Real Ubuntu GNOME Shell 46 / Mutter 46.2 / GJS through the FerrumOS Linux
# ABI, nested on the native wl_shm compositor with Xwayland and an X11 WM.
# The stager copies the host GNOME/Mesa closure into a 1 GiB FFS2 image; the
# gate starts the real shell and requires the mapped, painted GNOME top bar
# and desktop in QMP pixels.  This is a nested development session, not a
# full GNOME OS login: there is no gnome-session/system bus/gsd/colord/ibus
# and no GPU acceleration.  See docs/DESKTOP.md.
test-gnome: $(BIOS_IMG) $(HOSTFS_BIN) ffs2-tools $(DM_STAMP)
	@echo "== real GNOME Shell 46 nested via the Linux ABI (BIOS, virtio-gpu, QMP)"
	@set -eu; python3 tests/desktop/gnome_stage.py
	@set -eu; python3 tests/desktop/gnome_test.py

# GPU renderer proof for the GNOME closure: Mutter/Cogl runs on the guest
# virtio-gpu render node in headless virtual-monitor mode and must log
# GL_RENDERER: virgl.  The nested GPU pixel gate is
# tests/desktop/gnome_test.py --mode nested --gpu require, which requires the
# EGL Xlib red pixel and non-black QMP desktop pixels.
test-gnome-gpu: $(BIOS_IMG) $(HOSTFS_BIN) ffs2-tools $(DM_STAMP)
	@echo "== GNOME 46 headless Cogl/EGL virgl renderer (BIOS, virtio-gpu-gl)"
	@set -eu; python3 tests/desktop/gnome_stage.py
	@set -eu; FERRUM_GPU=require python3 tests/desktop/gnome_test.py --mode headless --gpu require

# Nested GNOME X11 GPU gate: Xwayland's glamor/DRI3 window must render a red
# EGL pixel, the parent must import the wl_drm prime buffer, and QMP must show
# the non-black GNOME top bar/wallpaper/stage.  This is GPU render plus CPU
# composite, not dmabuf scanout.
test-gnome-nested-gpu: $(BIOS_IMG) $(HOSTFS_BIN) ffs2-tools $(DM_STAMP)
	@echo "== GNOME 46 nested X11 virgl + QMP pixels (BIOS, virtio-gpu-gl)"
	@set -eu; python3 tests/desktop/gnome_stage.py
	@set -eu; FERRUM_GPU=require python3 tests/desktop/gnome_test.py --mode nested --gpu require

# Installable GNOME: the same real shell closure as a `.fpkg` v2 repository
# package, installed with the guest `pkg` manager into a fresh FFS2 image,
# listed by the session parser at the display-manager path and started with
# `ferrum-session --session gnome`.  QMP pixels prove the mapped top bar,
# Activities text and wallpaper; the session exits and the shell returns.
# The package is ~250 MiB and installing it needs a KVM host (or a long TCG
# run); the gate records the exact accel it used.
test-gnome-pkg: $(BIOS_IMG) $(HOSTFS_BIN) ffs2-tools $(USER_STAMP) $(DM_STAMP) $(WAYLAND_NATIVE_ELF)
	@echo "== installable ferrum-gnome .fpkg + ferrum-session login (BIOS, virtio-gpu, QMP)"
	# Publish under build/: the evidence copier runs even on a failed gate and
	# must never overwrite a previously committed PASS directory.
	@set -eu; QEMU_SLOTS=1 python3 tests/desktop/gnome_pkg_test.py --probe-timerfd --evidence build/gnome-pkg-evidence

# Installable GNOME with the virtio-gpu-gl renderer: the packaged launcher
# must select virgl, Xwayland's DRI3/prime path must paint, and QMP must show
# the non-black desktop.  The default package target above keeps the truthful
# 2D/softpipe fallback.
test-gnome-pkg-gpu: $(BIOS_IMG) $(HOSTFS_BIN) ffs2-tools $(USER_STAMP) $(DM_STAMP) $(WAYLAND_NATIVE_ELF)
	@echo "== installable ferrum-gnome .fpkg + virgl session (BIOS, virtio-gpu-gl, QMP)"
	@set -eu; QEMU_SLOTS=1 FERRUM_GPU=require python3 tests/desktop/gnome_pkg_test.py --gpu require --probe-timerfd --evidence build/gnome-pkg-evidence-gpu

test-dm-sddm: $(BIOS_IMG) $(FFS2_IMG) $(HOSTFS_BIN) $(PAM_STAMP) $(DM_STAMP) \
              $(WAYLAND_NATIVE_ELF) $(WL_DESKTOP_ELF) $(USER_STAMP) \
              $(BUILD)/de-session-client
	@echo "== SDDM-class greeter: typed PAM login -> installed Sway/GTK session -> logout (BIOS, QMP)"
	@set -eu; python3 tests/desktop/sddm_test.py

# Packaged SDDM gate: /bin/sddm + /bin/sddm-greeter read /etc/sddm.conf and
# the `ferrum-breeze` theme, list two real accounts from /etc/passwd, restore
# the remembered account/session, lock and power off through logind, and the
# image passes host fsck afterwards.  It is the SDDM-shaped product lane; it
# is not Qt/QML source compatibility.
test-sddm-full: $(BIOS_IMG) $(FFS2_IMG) $(HOSTFS_BIN) $(PAM_STAMP) $(DM_STAMP) \
                $(WAYLAND_NATIVE_ELF) $(WL_DESKTOP_ELF) $(USER_STAMP) \
                $(BUILD)/de-session-client
	@echo "== packaged SDDM: two accounts -> remembered session -> logind lock/power -> fsck (BIOS, QMP)"
	@set -eu; python3 tests/desktop/sddm_full_test.py

# GDM-shaped greeter gate: /bin/gdm + /bin/gdm-greeter, separately packaged
# from the SDDM and legacy dm lanes, with the GDM-shaped
# /etc/pam.d/gdm-password stack.
test-gdm-full: $(BIOS_IMG) $(FFS2_IMG) $(HOSTFS_BIN) $(PAM_STAMP) $(DM_STAMP) \
               $(WAYLAND_NATIVE_ELF) $(WL_DESKTOP_ELF) $(USER_STAMP) \
               $(BUILD)/de-session-client
	@echo "== packaged GDM-shaped greeter: PAM/logind session, remembered account, poweroff (BIOS, QMP)"
	@set -eu; python3 tests/desktop/gdm_test.py

test-dm-x11: $(BIOS_IMG) $(FFS2_IMG) $(HOSTFS_BIN) $(PAM_STAMP) $(DM_STAMP) \
             $(WAYLAND_NATIVE_ELF) $(WL_DESKTOP_ELF) $(USER_STAMP) \
             $(BUILD)/de-session-client
	@echo "== DM rootless Xwayland X11 session: greeter -> PAM/logind -> X11 WM/client -> logout (BIOS, QMP)"
	@set -eu; python3 tests/desktop/dm_x11_test.py

test-auth: $(BIOS_IMG) $(UEFI_IMG) $(HOSTFS_BIN) $(AUTH_ETC_STAMP) $(USER_STAMP)
	@echo "== auth host primitives (BLAKE2b/Argon2id/PHC/shadow/PAM)"
	@set -eu; tests/auth/run.sh
	@echo "== auth login/su/passwd + prompts (PTY, BIOS + UEFI)"
	@set -eu; python3 tests/auth/auth_test.py

hostfs: $(HOSTFS_BIN)

$(HOSTFS_BIN): hostfs/src/main.rs hostfs/Cargo.toml \
                $(wildcard ffs2/core/src/*.rs) $(wildcard ffs2/writer/src/*.rs) \
                $(wildcard ffs2/fsck/src/*.rs) ffs2/Cargo.toml
	@set -eu; cd hostfs && cargo build --release

# Native Boa runtime: M0 language, M1 CLI/file/promises, M2 timers/fetch/storage.
# The runtime lives on FerrumFS (/disk/bin/js), so this boots i440fx + ATA.
test-nativejs: $(BIOS_IMG) $(HOSTFS_BIN)
	@echo "== native Boa JS (BIOS, i440fx, TCG)"
	@set -eu; python3 tests/nativejs/run_tests.py

# Boa DOM -> HTML dump -> in-tree browser layout/paint + screenshot.
test-dom: $(BIOS_IMG) $(HOSTFS_BIN)
	@echo "== Boa DOM + browser render (BIOS, i440fx, TCG)"
	@set -eu; python3 tests/dom/dom_test.py

# Native POSIX shell core M1: builtins/parser/expansion through /bin/sh,
# compared with the host dash running through the Linux ABI as an oracle.
# Requires host dash, ld-linux and libc (the same inputs as test-linux).
test-shell: $(BIOS_IMG) hostfs
	@echo "== native POSIX shell core (BIOS, i440fx, TCG)"
	@set -eu; python3 tests/shell/posix_core_test.py

# Native `/bin/sh -i` on a real PTY: session/foreground pgrp setup, jobs,
# fg/bg, Ctrl-Z/Ctrl-C, SIGCONT, kill %n, wait status, exit status.
test-shelljobs: $(BIOS_IMG) $(UEFI_IMG)
	@echo "== native shell interactive job control (PTY, BIOS + UEFI)"
	@set -eu; python3 tests/shelljobs/shelljobs_test.py

# Native `/bin/sh -i` line editor + persistent history on real PTYs:
# arrows/Home/End, backspace/delete, Ctrl-U/K/W/L, history recall, Ctrl-C/D,
# HISTFILE persistence, ignoredups, HISTSIZE/HISTFILESIZE and fallbacks.
test-shell-edit: $(BIOS_IMG) $(UEFI_IMG)
	@echo "== native shell line editor + persistent history (PTY, BIOS + UEFI)"
	@set -eu; python3 tests/shell/lineedit_test.py

# Native basic userland (cp/mv/rm/mkdir/rmdir/touch/find/which/less) plus the
# nano-like /bin/edit TUI, driven through real PTYs on BIOS and UEFI.
test-userland: $(BIOS_IMG) $(UEFI_IMG)
	@echo "== native basic userland + editor (PTY, BIOS + UEFI)"
	@set -eu; tests/userland/run.sh

# /bin/larp: the live system report behind the README "Is this a LARP?"
# section.  It prints SYS_UNAME/SYS_INFO/SYS_MOUNTS/SYS_SESSION facts with a
# canonical --json form and a fabricated_metrics field that must stay 0.
# BIOS + UEFI.
test-larp: $(BIOS_IMG) $(UEFI_IMG)
	@echo "== live LARP report (BIOS + UEFI)"
	@set -eu; python3 tests/larp/larp_test.py

# /bin/status: live system status.  It reads SYS_UNAME/SYS_INFO/SYS_CRED/
# SYS_SESSION/SYS_MOUNTS/SYS_NETCTL/SYS_PS/SYS_AUDIT at run time and prints
# identity, usage, network, session/privilege, processes and audit events,
# with ANSI colour by default and canonical --json/--short/--check forms.
# BIOS + UEFI.
test-status: $(BIOS_IMG) $(UEFI_IMG)
	@echo "== system status report (BIOS + UEFI)"
	@set -eu; python3 tests/status/status_test.py

# /bin/htop and /bin/flex: full-screen terminals driven through a native PTY
# probe.  It checks first-frame markers, real key bytes (s/g/space/q) and exact
# termios restoration on BIOS and UEFI.
test-tui: $(BIOS_IMG) $(UEFI_IMG)
	@echo "== htop + flex TUI (PTY, BIOS + UEFI)"
	@set -eu; python3 tests/tui/tui_test.py

# Optional separate OpenTUI (Rust binding) flex implementation.  This is not
# part of the default image and never replaces /bin/flex: it is a Linux-ABI
# static binary linked against OpenTUI's upstream Zig-built native archive.
# Requires OPENTUI_LIB_DIR (extracted release) or OPENTUI_FLEX_BIN
# (prebuilt); see tests/tui/opentui_test.py.
test-flex-opentui: $(BIOS_IMG) $(FFS2_IMG) hostfs
	@echo "== OpenTUI flex (Linux ABI, PTY, BIOS)"
	@set -eu; python3 tests/tui/opentui_test.py

# Native per-task working directory: chdir/getcwd (106/107), relative-path
# resolution in the VFS, cwd inheritance across fork/spawn, and the native
# tools that were broken on relative operands.  Real PTYs, BIOS and UEFI.
# `ls` on a directory bigger than the readdir window (the kernel window is
# 4096, but the userland buffer was still 32, so /bin listed a prefix).
test-ls-bigdir: $(BIOS_IMG)
	@echo "== ls lists a directory larger than the old readdir window (BIOS)"
	@set -eu; python3 tests/userland/ls_bigdir_test.py

test-cwd: $(BIOS_IMG) $(UEFI_IMG)
	@echo "== native cwd + relative paths (PTY, BIOS + UEFI)"
	@set -eu; tests/cwd/run.sh

# 255-byte names: FerrumFS2 stores 255-byte names but the VFS cache held 63,
# so a host-created long name listed as an unopenable prefix.  A host fixture
# (short + 200 + 255 bytes) must list and `cat` exactly, a native probe must
# create/list/read 200 and 255, refuse 256 with ENAMETOOLONG, and the legacy
# 80-byte readdir stride must fail loudly.  BIOS + UEFI; TCG.
test-name-max: $(BIOS_IMG) $(UEFI_IMG) hostfs ffs2-tools
	@echo "== 255-byte VFS names: exact listing + exact read (BIOS + UEFI, TCG)"
	@set -eu; python3 tests/fs/name_max_test.py

# Native service supervisor: spawned native + Linux-ABI services, respawn
# backoff, bounded logs, AF_UNIX control CLI (LIST/STATUS/START/STOP/RESTART/
# SHUTDOWN), zombie reaping and clean shutdown.
test-svcd: $(BIOS_IMG) $(UEFI_IMG) ffs2-tools
	@echo "== native service supervisor + control CLI (BIOS + UEFI, TCG)"
	@set -eu; python3 tests/svcd/svcd_test.py

test-net-sockets: $(BIOS_IMG) hostfs
	@echo "== Linux AF_INET TCP poll/select test (BIOS, e1000)"
	@set -eu; python3 tests/net/socket_poll_test.py

# Native /bin/ping through SYS_PING (109): the kernel does the ICMP work, the
# ring-3 tool formats it.  Covers a normal reply, a large payload, a bounded
# timeout with no reply, the usage and resolver errors, and checks the tool
# never prints a fabricated ttl.  BIOS + e1000 + QEMU slirp.
test-ping: $(BIOS_IMG) hostfs
	@echo "== native /bin/ping over SYS_PING (BIOS, e1000)"
	@set -eu; python3 tests/net/ping_test.py --image $(BIOS_IMG) --mode bios

# AF_INET server sockets: guest-internal loopback (two processes) plus
# host -> guest HTTP through QEMU slirp hostfwd.
test-tcp-server: $(BIOS_IMG) hostfs
	@echo "== AF_INET server sockets: listen/accept/UDP bind + hostfwd (BIOS, e1000)"
	@set -eu; python3 tests/net/tcp_server_test.py

# TCP M4: RFC 7323 window scaling, TIME_WAIT 2MSL and socket reporting.
# One BIOS boot: kernel self-test, host interop with QEMU filter-dump window/
# option assertions, a 2 MiB transfer each way, and TIME_WAIT expiry.
test-tcp-m4: $(BIOS_IMG) hostfs
	@echo "== TCP M4: window scaling + TIME_WAIT (BIOS, e1000, TCG)"
	@set -eu; python3 tests/net/tcp_m4_test.py

# P8/O5 pipe wait queues: gate plus matched legacy/waitq latency and
# throughput in one QEMU/TCG boot.  Results under tests/perf/results/.
test-pipe: $(BIOS_IMG)
	@echo "== pipe wait-queue gate + legacy/waitq benchmark (BIOS, TCG)"
	@set -eu; python3 tests/perf/pipe_waitq_bench.py --quick --no-build --tag gate

bench-pipe: $(BIOS_IMG)
	@echo "== pipe wait-queue benchmark, 3 alternating runs (BIOS, TCG)"
	@set -eu; python3 tests/perf/pipe_waitq_bench.py --runs 3 --lat 500 \
	    --thr 4194304 --no-build --tag latest

# Native ABI M1: vDSO v2 clock + SYS_READV/SYS_WRITEV correctness and
# matched before/after probe.  Set BASE_KERNEL=/path/to/pre-m1/kernel.bin to
# also boot the baseline and print the two-kernel table.
test-abi-perf: $(BIOS_IMG) $(FFS2_IMG) hostfs
	@echo "== native ABI M1: vDSO clock + readv/writev (BIOS, TCG)"
	@set -eu; python3 tests/abi/abi_perf_test.py --no-build \
	    --tag $${ABI_PERF_TAG:-current} \
	    $(if $(BASE_KERNEL),--baseline-kernel $(BASE_KERNEL))

# Native-ABI performance lane: matched bench2 suite (native vs Linux), the
# paired before/after native A/B, and the ABI feature gate.  See
# docs/PERFORMANCE.md section 4.0.
bench-abi2: $(BIOS_IMG) $(FFS2_IMG) hostfs
	@echo "== native vs Linux bench2 (BIOS, TCG, 3 runs)"
	@set -eu; python3 tests/perf/bench2.py --no-build \
	    --tag $${BENCH2_TAG:-bench2-current}

bench-abi2-abi-perf: $(BIOS_IMG) $(FFS2_IMG) hostfs
	@echo "== native ABI gate (vDSO clock + readv/writev + pollset)"
	@set -eu; python3 tests/abi/abi_perf_test.py --no-build \
	    --tag $${ABI_PERF_TAG:-current}

test-native-perf: bench-abi2-abi-perf
	@echo "== native ABI performance lane gate passed"

test-net: $(BIOS_IMG)
	@echo "== network end-to-end test (BIOS, e1000, TCG)"
	@set -eu; python3 tests/net/net_test.py \
	    --image $(BIOS_IMG) --mode bios \
	    --log $(BUILD)/net-bios.log \
	    --screenshot $(BUILD)/net-bios.ppm

# NET-M1b settings CLI + store: defaults/GET/SET, hostname via SYS_HOSTNAME,
# bounded DHCP, static apply, invalid args, reboot persistence and boot
# re-apply (one image booted twice, then a no-DHCP boot for the timeout/fallback
# path and a QMP carrier-down ENETDOWN check).
test-settings: $(BIOS_IMG)
	@echo "== settings CLI + persistence (BIOS, e1000, TCG)"
	@set -eu; python3 tests/net/settings_test.py --image $(BIOS_IMG) \
	    --log $(BUILD)/settings-bios.log

# Native chmod/chown/ln/stat on a disposable FFS2 image.  The kernel shell
# `stat` exposes mode/uid/gid; /bin/stat reports the smaller native struct.
test-vfs-tools: $(BIOS_IMG)
	@echo "== native VFS tools: chmod/chown/ln/stat (BIOS, TCG)"
	@set -eu; tests/vfs_tools/run.sh

# virtio 1.0 modern PCI: blk transport, FFS2 mount/read/write, host fsck,
# persistence and 4Kn logical sectors; BIOS + UEFI.
test-virtio: test-virtio-blk test-virtio-net

test-virtio-blk: $(BIOS_IMG) $(UEFI_IMG) ffs2-tools
	@echo "== virtio-blk M1 (q35, modern PCI, FFS2 512/4Kn, BIOS+UEFI, TCG)"
	@set -eu; python3 tests/virtio/virtio_blk_test.py --mode both \
	    --log $(BUILD)/virtio-blk.log

# virtio-net: DHCP, ICMP, TCP/HTTP through the existing polled IPv4 stack,
# IPv6 loopback regression, serial + QMP queue evidence; BIOS + UEFI.
test-virtio-net: $(BIOS_IMG) $(UEFI_IMG)
	@echo "== virtio-net M1 (q35, modern PCI, DHCP/ping/HTTP, BIOS+UEFI, TCG)"
	@set -eu; python3 tests/virtio/virtio_net_test.py --mode both \
	    --log $(BUILD)/virtio-net.log

# IPv6 M1: ping6 ::1, ICMPv6/UDP/TCP over loopback, malformed-packet rejection
# and AF_INET6 sockets through the Linux ABI.  IPv4 is checked in the same boot.
test-ipv6: $(BIOS_IMG) hostfs
	@echo "== IPv6 M1: ::1 ICMPv6/UDP/TCP + AF_INET6 ABI (BIOS, e1000, TCG)"
	@set -eu; python3 tests/net/ipv6_test.py --mode bios

# IPv4 fragmentation/reassembly: the in-kernel fragment-path self-test plus a
# real 4000-byte ICMP exchange through QEMU slirp.  The guest must emit
# fragments on transmit, slirp must reassemble them, and the guest must
# reassemble slirp's fragmented 4000-byte reply; counters prove both directions.
test-ipv4-frag: $(BIOS_IMG)
	@echo "== IPv4 fragmentation/reassembly (BIOS, e1000, TCG)"
	@set -eu; python3 tests/net/ipv4_frag_test.py --image $(BIOS_IMG) --mode bios

# TCP/IP maturity: SACK/pacing/keepalive/cork/PMTU/UDP-ICMP/socket-option
# kernel self-test, then the software loss/reorder injector must still deliver
# a real 512 KiB upload and the option matrix must round-trip.  BIOS e1000.
test-net-maturity: $(BIOS_IMG) hostfs
	@echo "== TCP/IP maturity + loss/reorder injector (BIOS, e1000, TCG)"
	@set -eu; python3 tests/net/tcp_loss_test.py --mode bios

# Before/after throughput + request-latency table.  Pass BEFORE_IMG=... to
# compare a pre-change artifact tree; without it only the 'after' row is
# measured.
# DHCPv6 stateful address against a real host DHCPv6 server on a socket netdev.
test-dhcp6: $(BIOS_IMG) hostfs
	@echo "== DHCPv6 Solicit/Advertise/Request/Reply + renewal (BIOS, TCG)"
	@set -eu; python3 tests/net/dhcp6_test.py

test-net-ab: $(BIOS_IMG) hostfs
	@echo "== network A/B throughput + latency (BIOS, e1000, TCG)"
	@set -eu; python3 tests/net/net_ab_bench.py \
	    $(if $(BEFORE_IMG),--before-img $(BEFORE_IMG)) \
	    --after-img $(BIOS_IMG) --label after --tag $${NET_AB_TAG:-latest}

test-net-e1000e: $(BIOS_IMG)
	@echo "== network end-to-end test (BIOS, 82574L/e1000e, TCG)"
	@set -eu; FERRUM_NIC_MODEL=e1000e python3 tests/net/net_test.py \
	    --image $(BIOS_IMG) --mode bios --expect-driver e1000e \
	    --log $(BUILD)/net-e1000e-bios.log \
	    --screenshot $(BUILD)/net-e1000e-bios.ppm

# e1000e one-vector MSI-X + IPv4 TCP/UDP checksum offload: `irq on|off`
# polled comparison, offload on/off fallback counters, host pcap checksum
# verification, raw-socket RX good/bad injection and a malformed-frame bounds
# pass.  BIOS + UEFI e1000e plus a truthfulness boot on the 82540EM e1000.
test-net-msix: $(BIOS_IMG) $(UEFI_IMG)
	@echo "== e1000e MSI-X + checksum offload (BIOS+UEFI, TCG)"
	@set -eu; python3 tests/net/msix_offload_test.py \
	    --image $(BIOS_IMG) --uefi-image $(UEFI_IMG) --mode both \
	    --log $(BUILD)/msix-offload.log

# Legacy Realtek RTL8139: explicit -netdev/-device pair, DHCP/ping/HTTP,
# native socket path and a QEMU monitor link down/up recovery.  BIOS+UEFI.
test-net-rtl8139: $(BIOS_IMG) $(UEFI_IMG)
	@echo "== RTL8139 network end-to-end test (BIOS+UEFI, TCG)"
	@set -eu; python3 tests/net/rtl8139_test.py --mode both \
	    --log $(BUILD)/net-rtl8139.log

# Bounded multi-NIC + 802.1Q VLAN gate.  Two e1000/e1000e NICs on separate
# QEMU user-net subnets prove per-interface DHCP/ARP/ICMP/TCP/HTTP, route
# selection and no cross-interface ARP.  A QEMU socket-netdev peer carries raw
# 802.1Q frames for eth0.100: tag insert/strip, per-VLAN DHCP/ARP/ping and
# untagged/VLAN isolation (BIOS+UEFI, TCG).
test-net-vlan: $(BIOS_IMG) $(UEFI_IMG)
	@echo "== multi-NIC + 802.1Q VLAN gate (BIOS+UEFI, e1000, TCG)"
	@set -eu; python3 tests/net/vlan_multinic_test.py --part both --mode both

# NET-M1a link truth: QMP set_link off/on, debounced down/up edges, TX
# failure while down, DHCP-on-link-up and ICMP recovery.  e1000e + virtio-net.
test-net-link: $(BIOS_IMG) $(UEFI_IMG)
	@echo "== NET-M1a link-state gate (e1000e + virtio-net, BIOS+UEFI, TCG)"
	@set -eu; python3 tests/net/net_link_test.py --nic e1000e --mode both \
	    --log $(BUILD)/net-link-e1000e.log
	@set -eu; python3 tests/net/net_link_test.py --nic virtio --mode both \
	    --log $(BUILD)/net-link-virtio.log

# Desktop end-to-end test: boots, drives the GUI with synthetic mouse and
# keyboard input through the QEMU monitor, and asserts on screenshots plus a
# serial `dump` of the terminal scrollback.  It needs a graphical device
# (`-vga std` for BIOS) and is much slower than the serial suite, so it is not
# part of `make test`; run it explicitly.  KVM is used when available.
# Screenshots: build/gui-*-bios.png, build/gui-*-uefi.png
test-browser: $(BIOS_IMG)
	@echo "== browser end-to-end test (BIOS, e1000, TCG)"
	@set -eu; python3 tests/browser/browser_test.py

test-browser-css: $(BIOS_IMG) hostfs
	@echo "== browser external stylesheet test (BIOS, TCG)"
	@set -eu; python3 tests/browser/js_test.py --page css.html --title 'CSS-OK 42424' --writes 0 --extra style.css

test-browser-tls: $(BIOS_IMG)
	@echo "== browser HTTPS/TLS test (BIOS, e1000, TCG)"
	@set -eu; python3 tests/browser/tls_test.py

# Loads a real public page (https://example.com/) through QEMU slirp: DNS,
# TCP, TLS 1.3, ALPN h2, HTTP/2 and paint.  Skips with the failing layer when
# the host itself has no outbound network; never passes without pixels.
test-browser-external: $(BIOS_IMG)
	@echo "== browser external-site test (BIOS, e1000, QEMU slirp, TCG)"
	@set -eu; python3 tests/browser/external_test.py

test-browser-native: test-browser-native-abi $(BIOS_IMG) hostfs
	@echo "== native browser engine DOM/HTML/CSS/JS suite (BIOS, i440fx, TCG)"
	@set -eu; python3 tests/browser/native_test.py

# One chrome-less native Wayland xdg_toplevel backed by the in-tree engine:
# file:// and local HTTP, QMP pixels, pointer/keyboard/scroll, the kernel text
# clipboard, the bounded JS<->native bridge, back/history, an error page and
# clean close.  Not a second browser and not WebKit/Chromium parity.
test-webview: $(BIOS_IMG) $(FFS2_IMG) $(WAYLAND_NATIVE_ELF) $(USER_STAMP) $(WEBVIEW_ELF) $(HOSTFS_BIN)
	@echo "== native webview component (BIOS, q35, virtio-gpu, QMP)"
	@set -eu; TEST_TMPDIR=$(TEST_TMPDIR) QEMU_SLOTS=1 python3 tests/webview/webview_test.py

$(WEBVIEW_ELF): $(USER_STAMP)
	@test -f $@ || { echo "missing $@; remove $(USER_STAMP) and rerun make" >&2; false; }

# The shipping /bin/browser links the no_std Boa engine and its native DOM
# bridge.  This gate runs the same 71-check page as test-browser-native and
# requires the Boa startup marker, DOM mutations, timers, events and pixels.
# Static native ABI only.
test-browser-boa: $(BIOS_IMG) $(USER_STAMP) hostfs
	@echo "== Boa page scripting in the native browser (BIOS, i440fx, TCG)"
	@set -eu; python3 tests/browser/boa_test.py

test-browser-native-abi: $(USER_STAMP)
	@echo "== native browser ABI guard (host-only)"
	@python3 tools/check_native_browser.py

# HTTP/2 framing + HPACK unit vectors on the host, then ALPN h2/HTTP/1.1
# fallback, redirects, large header/body blocks, malformed frames and
# certificate failures against host TLS origins (QEMU user-net, TCG).
test-browser-http2: $(BIOS_IMG)
	@echo "== browser HTTP/2 host unit vectors"
	@set -eu; python3 tests/browser/http2/unit_test.py
	@echo "== browser HTTP/2 host framing/HPACK integration"
	@set -eu; python3 tests/browser/http2/host_h2_test.py
	@echo "== browser HTTP/2 host full-stack TLS/HPACK/large-transfer"
	@set -eu; python3 tests/browser/http2/host_tls_test.py
	@echo "== browser HTTP/2 end-to-end test (BIOS, e1000, TCG)"
	@set -eu; python3 tests/browser/http2/http2_test.py

test-browser-img: $(BIOS_IMG) hostfs
	@echo "== browser PNG image test (BIOS, i440fx/FerrumFS + e1000, TCG)"
	@set -eu; python3 tests/browser/img_test.py

# Real Mozilla Firefox 160.0.1 through FerrumOS's Linux x86_64 ABI, not a
# browser reimplementation.  Never fetches automatically: without the pinned
# cached bundle it prints the exact fetch command and exits nonzero.  The
# 2 GiB disposable image carries the bundle, host library closure, a writable
# profile and a local HTML page; BIOS + UEFI run sequentially with TCG.
test-firefox:
	@if [ ! -x compat/firefox/cache/firefox/firefox-bin ]; then \
	    echo "== real Firefox 160.0.1 (Linux ABI): SKIP"; \
	    echo "   no cached bundle at compat/firefox/cache/firefox"; \
	    echo "   run: compat/firefox/fetch.sh"; \
	    echo "   then: python3 compat/firefox/stage-libs.py"; \
	    exit 2; \
	fi
	@$(MAKE) --no-print-directory $(BIOS_IMG) $(ESP_IMG) hostfs
	@echo "== real Firefox 160.0.1 through the Linux ABI (BIOS + UEFI, TCG)"
	@set -eu; python3 tests/firefox/firefox_test.py --mode both --stage all \
	    --image "$${FIREFOX_IMAGE:-}" --timeout "$${FIREFOX_TIMEOUT:-900}"

# First non-headless Firefox window milestone: the real Firefox 160.0.1
# binary, launched through /disk/bin/moz-launch (so the kernel's
# firefox_env()/MOZ_HEADLESS=1 does not match), connects to the shipped
# Wayland compositor and maps an xdg_toplevel.  PASS requires serial
# WAYLAND-* markers, no headless banner/X11 fallback/shm failure, and QMP
# scanout pixels inside the mapped rectangle.  It is a blank-toplevel proof,
# not a page/network/input/GPU or desktop-parity claim.  BIOS-only in M1.
test-firefox-window: $(KERNEL_BIN) $(STAGE1) $(STAGE2) $(WAYLAND_ELF) $(HOSTFS_BIN) ffs2-tools
	@if [ ! -x compat/firefox/cache/firefox/firefox-bin ]; then \
	    echo "== Firefox Wayland window (Linux ABI): SKIP"; \
	    echo "   no cached bundle at compat/firefox/cache/firefox"; \
	    echo "   run: compat/firefox/fetch.sh"; \
	    echo "   then: python3 compat/firefox/stage-libs.py"; \
	    exit 2; \
	fi
	@echo "== Firefox 160.0.1 non-headless Wayland window (q35, TCG, QMP)"
	@set -eu; QEMU_SLOTS=1 python3 tests/firefox/firefox_test.py \
	    --mode bios --stage window \
	    --timeout "$${FIREFOX_WINDOW_TIMEOUT:-1800}" \
	    --window-image "$${FIREFOX_WINDOW_IMAGE:-build/firefox-window-bios.img}" \
	    --evidence-dir "$${FIREFOX_WINDOW_EVIDENCE:-}"

# Host-only regression test for the Gecko-log evidence pipeline used by the two
# window stages above.  No kernel, image or QEMU: it proves that a per-process
# MOZ_LOG clipped for the report still contains the navigation lines the
# harness draws its conclusions from.  Cheap enough to run on every change to
# tests/firefox/firefox_test.py.
test-firefox-log-evidence:
	@echo "== Firefox Gecko-log evidence pipeline (host, no QEMU)"
	@python3 tests/firefox/log_evidence_test.py
	@echo "== Firefox lifecycle trace parser (host, no QEMU)"
	@python3 tests/firefox/lifecycle_test.py
	@echo "== Firefox bundle walk (host, skips live update state)"
	@python3 tests/firefox/bundle_walk_test.py

# Opt-in local-page stage: the same non-headless Wayland path loads
# file:///disk/window-page.html (tests/firefox/window-page.html) instead of
# about:blank.  PASS additionally requires the three large red/green/blue
# page blocks, the white band and dark text pixels inside the QMP-visible
# toplevel; the chrome-only blank proof is not relaxed.  BIOS-only in this
# milestone.  `make test-firefox-window` remains the about:blank gate.
test-firefox-window-page: test-firefox-log-evidence $(KERNEL_BIN) $(STAGE1) $(STAGE2) $(WAYLAND_ELF) $(HOSTFS_BIN) ffs2-tools
	@if [ ! -x compat/firefox/cache/firefox/firefox-bin ]; then \
	    echo "== Firefox Wayland window page (Linux ABI): SKIP"; \
	    echo "   no cached bundle at compat/firefox/cache/firefox"; \
	    echo "   run: compat/firefox/fetch.sh"; \
	    echo "   then: python3 compat/firefox/stage-libs.py"; \
	    exit 2; \
	fi
	@echo "== Firefox 160.0.1 non-headless Wayland local page (q35, TCG, QMP)"
	@set -eu; QEMU_SLOTS=1 python3 tests/firefox/firefox_test.py \
	    --mode bios --stage window-page \
	    --timeout "$${FIREFOX_WINDOW_PAGE_TIMEOUT:-1800}" \
	    --window-image "$${FIREFOX_WINDOW_IMAGE:-build/firefox-window-bios.img}" \
	    --evidence-dir "$${FIREFOX_WINDOW_PAGE_EVIDENCE:-}"

# Pointer/keyboard gate: the same real Firefox/Wayland toplevel loads
# file:///disk/window-input.html, whose own script reports each control's CSS
# rect through dump() and whose listeners change the scanout (button flip) and
# the xdg_toplevel title (typed field).  PASS requires the multi-process
# sandboxed path and the page's own reaction to QMP input, never a harness
# write.  It shares the e10s content-paint prerequisite with window-page; on
# 2026-12-05 that prerequisite is still red, so this gate reports the same
# "no fixture pixels" failure and makes no input claim for Firefox.
test-firefox-window-input: test-firefox-log-evidence $(KERNEL_BIN) $(STAGE1) $(STAGE2) $(WAYLAND_ELF) $(HOSTFS_BIN) ffs2-tools
	@if [ ! -x compat/firefox/cache/firefox/firefox-bin ]; then \
	    echo "== Firefox Wayland input window (Linux ABI): SKIP"; \
	    echo "   no cached bundle at compat/firefox/cache/firefox"; \
	    echo "   run: compat/firefox/fetch.sh"; \
	    echo "   then: python3 compat/firefox/stage-libs.py"; \
	    exit 2; \
	fi
	@echo "== Firefox 160.0.1 pointer/keyboard window gate (q35, TCG, QMP)"
	@set -eu; QEMU_SLOTS=1 python3 tests/firefox/firefox_test.py \
	    --mode bios --stage window-input \
	    --timeout "$${FIREFOX_WINDOW_INPUT_TIMEOUT:-1800}" \
	    --window-image "$${FIREFOX_WINDOW_IMAGE:-build/firefox-window-bios.img}" \
	    --evidence-dir "$${FIREFOX_WINDOW_INPUT_EVIDENCE:-}"

# Network window gate: the same real Firefox/Wayland toplevel loads a page
# over the network.  Stage 1 follows an HTTP 302 to a trusted HTTPS URL (the
# gate's test CA is imported into the disposable profile with `C,,` SSL trust)
# and requires the exact final URL in the xdg_toplevel title plus the fixture
# pixels.  Stage 2 points at a second HTTPS listener whose self-signed
# certificate is not trusted and requires a failed handshake, no HTTP request
# on that listener, and no fixture pixels in the QMP frame.  Verification is
# never disabled and there is no plaintext fallback.  The host server log is
# part of the evidence.  BIOS-only.
test-firefox-window-net: test-firefox-log-evidence $(KERNEL_BIN) $(STAGE1) $(STAGE2) $(WAYLAND_ELF) $(HOSTFS_BIN) ffs2-tools
	@if [ ! -x compat/firefox/cache/firefox/firefox-bin ]; then \
	    echo "== Firefox Wayland network window (Linux ABI): SKIP"; \
	    echo "   no cached bundle at compat/firefox/cache/firefox"; \
	    echo "   run: compat/firefox/fetch.sh"; \
	    echo "   then: python3 compat/firefox/stage-libs.py"; \
	    exit 2; \
	fi
	@echo "== Firefox 160.0.1 network window gate (q35, QMP, HTTP->HTTPS + TLS failure)"
	@set -eu; QEMU_SLOTS=1 python3 tests/firefox/firefox_test.py \
	    --mode bios --stage window-net \
	    --timeout "$${FIREFOX_WINDOW_NET_TIMEOUT:-1800}" \
	    --net-image "$${FIREFOX_WINDOW_NET_IMAGE:-build/firefox-window-net-bios.img}" \
	    --evidence-dir "$${FIREFOX_WINDOW_NET_EVIDENCE:-}"

# Audio window gate: the sandboxed e10s content process decodes a local WAV
# and plays it through the real host libpulse.so.0/cubeb client into the
# native FerrumOS PulseAudio server (protocol v20) and the emulated HDA
# codec.  PASS requires the page's title to reach the media ended state, the
# unchanged red/green/blue/white/text pixel proof, and QEMU's independent WAV
# capture to contain a sustained tone at the fixture frequency (rms/peak and
# Goertzel target-vs-neighbour checks).  QEMU uses `hda-output` because
# hda-duplex asks the wav backend for an absent ADC on QEMU 11.1.2.  BIOS-only.
test-firefox-window-audio: test-firefox-log-evidence $(BIOS_IMG) $(HOSTFS_BIN) ffs2-tools
	@if [ ! -x compat/firefox/cache/firefox/firefox-bin ]; then \
	    echo "== Firefox Wayland audio window (Linux ABI): SKIP"; \
	    echo "   no cached bundle at compat/firefox/cache/firefox"; \
	    echo "   run: compat/firefox/fetch.sh"; \
	    echo "   then: python3 compat/firefox/stage-libs.py"; \
	    exit 2; \
	fi
	@echo "== Firefox 160.0.1 audio page in the Wayland window (q35, HDA WAV, QMP)"
	@set -eu; QEMU_SLOTS=1 python3 tests/firefox/firefox_test.py \
	    --mode bios --stage window-audio \
	    --timeout "$${FIREFOX_WINDOW_AUDIO_TIMEOUT:-1800}" \
	    --audio-image "$${FIREFOX_WINDOW_AUDIO_IMAGE:-build/firefox-window-audio-bios.img}" \
	    --evidence-dir "$${FIREFOX_WINDOW_AUDIO_EVIDENCE:-}"

# Headless variant: same image, native Pulse server, real libpulse/cubeb and
# QEMU HDA WAV capture, but Firefox --headless and cubeb in-process so the
# proof does not depend on GTK/Wayland or the blocked AudioIPC path.  No
# content-sandbox, QMP-pixel or toplevel claim; window-audio remains the
# stricter sandboxed window gate.
test-firefox-audio-headless: test-firefox-log-evidence $(BIOS_IMG) $(HOSTFS_BIN) ffs2-tools
	@if [ ! -x compat/firefox/cache/firefox/firefox-bin ]; then \
	    echo "== Firefox headless audio (Linux ABI): SKIP"; \
	    echo "   no cached bundle at compat/firefox/cache/firefox"; \
	    echo "   run: compat/firefox/fetch.sh"; \
	    exit 2; \
	fi
	@echo "== Firefox 160.0.1 real WAV through native PulseAudio (q35, HDA WAV)"
	@set -eu; QEMU_SLOTS=1 \
	    FERRUM_FIREFOX_WINDOW_EXTRA_PREFS=tests/firefox/window-audio-nosandbox-prefs.js \
	    FERRUM_AUDIO_NOSANDBOX=1 \
	    python3 tests/firefox/firefox_test.py \
	    --mode bios --stage window-audio-headless \
	    --timeout "$${FIREFOX_AUDIO_HEADLESS_TIMEOUT:-1200}" \
	    --audio-image "$${FIREFOX_AUDIO_HEADLESS_IMAGE:-build/firefox-audio-headless-nosandbox-bios.img}" \
	    --evidence-dir "$${FIREFOX_AUDIO_HEADLESS_EVIDENCE:-}"

# Guest NSS SQL gate: an HTTPS listener requires a client certificate signed
# by the gate CA.  The disposable profile's cert9.db holds the CA and the
# personal certificate, key4.db holds the matching private key, and Firefox
# must open both to complete the handshake.  The server records the peer
# certificate subject, so a synthetic or pre-handshake claim cannot pass.
# BIOS-only.
test-firefox-window-nss: test-firefox-log-evidence $(BIOS_IMG) $(HOSTFS_BIN) ffs2-tools
	@if [ ! -x compat/firefox/cache/firefox/firefox-bin ]; then \
	    echo "== Firefox Wayland NSS window (Linux ABI): SKIP"; \
	    echo "   no cached bundle at compat/firefox/cache/firefox"; \
	    echo "   run: compat/firefox/fetch.sh"; \
	    echo "   then: python3 compat/firefox/stage-libs.py"; \
	    exit 2; \
	fi
	@echo "== Firefox 160.0.1 guest cert9.db/key4.db mutual TLS (q35, QMP)"
	@set -eu; QEMU_SLOTS=1 FERRUM_FIREFOX_RAM_PROFILE=1 \
	    python3 tests/firefox/firefox_test.py \
	    --mode bios --stage window-nss \
	    --timeout "$${FIREFOX_WINDOW_NSS_TIMEOUT:-1800}" \
	    --nss-image "$${FIREFOX_WINDOW_NSS_IMAGE:-build/firefox-window-nss-bios.img}" \
	    --evidence-dir "$${FIREFOX_WINDOW_NSS_EVIDENCE:-}"

# Experimental, not part of the OS image: a pinned upstream Blitz build that
# parses local HTML, resolves CSS with Stylo, lays out with Taffy/Parley and
# paints with the CPU Vello backend.  The host target is a fast reference.
# The guest target dlopens the 19 MB shared object through the Linux ABI,
# renders tests/blitz/fixture.html inside FerrumOS, extracts the PPM and
# requires it to be byte-identical to the host render.  See docs/BROWSER.md.
test-blitz: test-blitz-guest

test-blitz-host:
	@echo "== Blitz host reference render (Stylo/Taffy/Parley/Vello CPU)"
	@set -eu; python3 tests/blitz/host_test.py

test-blitz-guest: test-blitz-host $(BIOS_IMG) hostfs
	@echo "== Blitz Linux-ABI guest render (BIOS, dlopen .so, TCG)"
	@set -eu; python3 tests/blitz/guest_test.py --mode bios

test-blitz-uefi: $(UEFI_IMG) hostfs
	@echo "== Blitz Linux-ABI guest render (UEFI, dlopen .so, TCG)"
	@set -eu; python3 tests/blitz/guest_test.py --mode uefi

test-usb: $(BIOS_IMG)
	@echo "== USB xHCI/HID test (BIOS, qemu-xhci, TCG)"
	@set -eu; python3 tests/usb/usb_test.py \
	    --image $(BIOS_IMG) --mode bios \
	    --log $(BUILD)/usb-bios.log \
	    --screenshot $(BUILD)/usb-bios.ppm

test-usb-storage: $(BIOS_IMG) hostfs ffs2-tools
	@echo "== USB xHCI/BOT mass-storage test (BIOS, qemu-xhci, FAT32/FerrumFS/FFS2/GPT/4Kn/2.25TiB, TCG)"
	@set -eu; python3 tests/usb/usb_storage_test.py \
	    --image $(BIOS_IMG) --log $(BUILD)/usb-storage.log

test-usb-hub: $(BIOS_IMG)
	@echo "== USB xHCI hub/topology/hotplug test (BIOS, qemu-xhci, TCG)"
	@set -eu; python3 tests/usb/usb_hub_test.py \
	    --image $(BIOS_IMG) --log $(BUILD)/usb-hub.log

test-usb3: $(BIOS_IMG)
	@echo "== USB 3.x SuperSpeed xHCI/BOT test (BIOS, qemu-xhci, TCG)"
	@set -eu; python3 tests/usb/usb3_test.py \
	    --image $(BIOS_IMG) --log $(BUILD)/usb3.log

# AR9271/ath9k_htc M0: host parser/firmware checks plus the no-device boot
# cases.  QEMU has no WiFi model; this is not a hardware-association test.
test-wifi: $(BIOS_IMG) $(UEFI_IMG)
	@echo "== AR9271 WiFi M0 parser/firmware + no-device boot (BIOS+UEFI, TCG)"
	@set -eu; tests/wifi/run.sh
	@set -eu; QEMU_SLOTS=1 python3 tools/test_qemu.py --mode bios \
	    --image $(BIOS_IMG) --commands tests/wifi/wifi_boot_cases.txt \
	    --log $(BUILD)/wifi-boot-bios.log
	@set -eu; QEMU_SLOTS=1 python3 tools/test_qemu.py --mode uefi \
	    --image $(UEFI_IMG) --commands tests/wifi/wifi_boot_cases.txt \
	    --log $(BUILD)/wifi-boot-uefi.log

test-fs: $(BIOS_IMG) hostfs ffs2-tools
	@echo "== native symlink + hard-link test (memfs/FFS2)"
	@set -eu; python3 tests/fs/links_test.py
	@echo "== multi-filesystem mount + FAT32 test (pc/IDE)"
	@set -eu; python3 tests/fs/mount_fat_test.py
	@echo "== AHCI/NVMe scratch mount test (q35)"
	@set -eu; python3 tests/fs/ahci_nvme_mount_test.py
	@echo "== FerrumFS2 read-only mount test (ATA + AHCI + NVMe)"
	@set -eu; python3 tests/fs/ffs2_mount_test.py
	@echo "== negative FAT32 validation tests (q35)"
	@set -eu; python3 tests/fs/fat_negative_test.py

ffs2-tools:
	@echo "== FerrumFS2 host tools"
	@set -eu; cd . && cargo build --release --manifest-path ffs2/Cargo.toml

test-ffs2: $(BIOS_IMG) ffs2-tools
	@echo "== FerrumFS2 read-only kernel mount test (ATA + AHCI + NVMe)"
	@set -eu; python3 tests/fs/ffs2_mount_test.py
	@echo "== FerrumFS2 kernel read-write + COW crash test"
	@set -eu; python3 tests/fs/ffs2_rw_test.py
	@echo "== FerrumFS2 xattr + POSIX ACL test (Linux ABI, crash, corruption)"
	@set -eu; python3 tests/fs/ffs2_xattr_test.py
	@echo "== FerrumFS2 persistent snapshots (M2)"
	@set -eu; python3 tests/fs/ffs2_snapshot_test.py
	@echo "== FerrumFS2 fragmented derived trees (multi-level free/refcount)"
	@set -eu; python3 tests/fs/ffs2_fragmented_test.py

test-ffs2-rw: $(BIOS_IMG) ffs2-tools
	@echo "== FerrumFS2 kernel read-write + COW crash test"
	@set -eu; python3 tests/fs/ffs2_rw_test.py
	@echo "== FerrumFS2 persistent snapshots (M2)"
	@set -eu; python3 tests/fs/ffs2_snapshot_test.py
	@echo "== FerrumFS2 fragmented derived trees (multi-level free/refcount)"
	@set -eu; python3 tests/fs/ffs2_fragmented_test.py

test-ffs2-snap: $(BIOS_IMG) ffs2-tools
	@echo "== FerrumFS2 persistent snapshots (M2)"
	@set -eu; python3 tests/fs/ffs2_snapshot_test.py

# Host on-disk quota (tree 10) + fallocate/punch format tests, then the guest
# serial path: fsquota set/list, quota-hard-limit EDQUOT, fallocate mode 0,
# KEEP_SIZE and PUNCH_HOLE through the Linux ABI, and statvfs/st_blocks.
test-ffs2-quota: $(BIOS_IMG) ffs2-tools
	@echo "== FFS2 quota tree + fallocate/punch host-format suite"
	@set -eu; python3 tests/ffs2/test_quota.py
	@echo "== FFS2 quota + fallocate guest serial path (BIOS)"
	@set -eu; python3 tests/fs/ffs2_quota_guest_test.py

# Opt-in commit-latency benchmark: a 1.5 GiB FFS2 volume with ~99k allocated
# blocks and repeated small profile-like writes.  The image is cached under
# build/ (1.5 GiB sparse), so the first run builds it and later runs reuse it.
test-ffs2-perf: $(BIOS_IMG) ffs2-tools
	@echo "== FFS2 large-image commit latency (1.5 GiB, ~99k blocks)"
	@set -eu; python3 tests/fs/ffs2_commit_perf_test.py --tag make \
	    --cache-image $(BUILD)/ffs2-commit-perf.img

# >256 MiB file on FFS2 end to end: streaming Linux-ABI writes, fsync,
# guest read-back, host ffs2-read hash/fsck, snapshot COW, delete and
# reclamation.  Builds its own 1 GiB sparse test disk with a 768 MiB FFS2
# partition so the default 512 MiB image stays small.
test-largefile: $(BIOS_IMG) ffs2-tools
	@echo "== FerrumFS2 >256 MiB file + snapshot COW test (BIOS, TCG)"
	@set -eu; python3 tests/fs/largefile_test.py

# Vulkan V0: stage the host loader + lavapipe (software Vulkan) closure into a
# dedicated FFS2 disk and prove loader/ICD discovery + device enumeration under
# the Linux ABI.  This is API/loader evidence only: no device, queue,
# swapchain, shader, rendered pixel, GPU or Venus path is claimed.
test-egl: $(KERNEL_BIN) $(STAGE1) $(STAGE2) ffs2-tools
	@echo "== Mesa softpipe EGL/GLES2 + GBM + render node + Wayland shm (BIOS, TCG)"
	@set -eu; python3 tests/gpu/egl_test.py

# Virgl 3D: real Mesa virtio_gpu_dri.so through EGL/GBM on the virtio-gpu
# render node.  Skips with an explicit reason when the host has no openable
# render node or QEMU cannot initialize virglrenderer; it does not fake a pass.
test-virgl: $(KERNEL_BIN) $(STAGE1) $(STAGE2) ffs2-tools
	@echo "== Mesa virgl EGL/GLES2 3D + host readback (BIOS, TCG, virtio-gpu-gl)"
	@set -eu; python3 tests/gpu/virgl_test.py

# Native AMD/NVIDIA GPU stack: the driver sequencing (probe, PSP/SMU, GSP,
# GMC/PFIFO, rings and fences, EDID/DP, modeset) runs against the in-tree
# register model, and the guest proves the driver declines cleanly when no
# matching hardware is present.  There is no physical AMD/NVIDIA card here.
test-gpu-hw: $(BIOS_IMG) $(KERNEL_BIN)
	@echo "== native AMD/NVIDIA GPU stack (host driver suite + guest enumeration)"
	@set -eu; python3 tests/gpu/native_test.py

# Full EGL/GBM window-surface -> ADDFB2 -> direct virgl scanout path.  The
# client is a real Mesa virgl client; the kernel binds the host virgl texture
# to scanout 0 and the gate proves the exact resource id from live KMS state
# and the QEMU trace.  QEMU 8.2 cannot QMP-capture a GL scanout, so the gate
# records that blocker instead of claiming QMP pixels.  Skips honestly when
# the host has no virgl/egl-headless backend.
test-egl-gbm: $(KERNEL_BIN) $(STAGE1) $(STAGE2) ffs2-tools
	@echo "== Mesa virgl EGL/GBM window -> ADDFB2 direct scanout (BIOS, TCG, virtio-gpu-gl)"
	@set -eu; python3 tests/gpu/virgl_test.py --egl-gbm

# EGLImage + dma-buf interop: EGL_MESA_image_dma_buf_export of a render
# target, EGL_EXT_image_dma_buf_import of the exported fd (with the real
# modifier/stride/offset), glEGLImageTargetTexture2DOES sampling, a CPU map
# of the same dma-buf (compositor freshness), two contexts switched across
# two surfaces, and eglSwapBuffersWithDamageKHR + swap interval on the GBM
# window.  The gate prints the guest renderer and only calls itself a virgl
# pass when the renderer string is virgl.
test-egl-image: $(KERNEL_BIN) $(STAGE1) $(STAGE2) ffs2-tools
	@echo "== Mesa EGLImage <-> dma-buf export/import + multi-context (BIOS, TCG, virtio-gpu-gl)"
	@set -eu; python3 tests/gpu/virgl_test.py --egl-image

# Real Xwayland GLX gate: unmodified glxinfo (direct DRI3, renderer=virgl,
# glvnd libGLX_mesa loaded), glxgears QMP pixels, and GTK3/GTK4 GtkGLArea
# QMP green frames.  No software fallback is accepted when GPU is required.
test-gl-clients: $(BIOS_IMG) $(HOSTFS_BIN) ffs2-tools $(DM_STAMP)
	@echo "== real Xwayland GLX: glxinfo/glxgears + GTK3/4 GtkGLArea (BIOS, QMP)"
	@set -eu; python3 tests/desktop/gnome_stage.py
	@set -eu; FERRUM_GPU=require python3 tests/desktop/gnome_test.py --mode glx --gpu require

# Compositor-level zero-copy dma-buf scanout: a real GBM/EGL virgl client
# commits two exported buffers through zwp_linux_dmabuf_v1 v3; the native
# compositor imports them via PRIME_FD_TO_HANDLE, binds them with ADDFB2 and
# proves SET_SCANOUT/RESOURCE_FLUSH in the QEMU trace with no host->guest
# transfer.  A wl_shm companion keeps the ordinary CPU/QMP path covered.
test-dmabuf: $(KERNEL_BIN) $(STAGE1) $(STAGE2) $(WAYLAND_NATIVE_ELF) $(WL_CLIENT_ELF) ffs2-tools
	@echo "== linux-dmabuf -> compositor PRIME import -> zero-copy scanout (BIOS, TCG, virtio-gpu-gl)"
	@set -eu; python3 tests/gpu/dmabuf_test.py

test-vulkan: $(BIOS_IMG) ffs2-tools
	@echo "== Vulkan V0 loader + lavapipe enumeration (BIOS, TCG)"
	@set -eu; python3 tests/vulkan/vk_test.py

test-vulkan-compute: $(BIOS_IMG) ffs2-tools
	@echo "== Vulkan V1 headless compute + exact byte check (BIOS, TCG)"
	@set -eu; python3 tests/vulkan/vk_test.py --compute

test-fs-ahci: $(BIOS_IMG) hostfs
	@echo "== AHCI/NVMe scratch mount test (q35)"
	@set -eu; python3 tests/fs/ahci_nvme_mount_test.py
	@echo "== negative FAT32 validation tests (q35)"
	@set -eu; python3 tests/fs/fat_negative_test.py

# ext2/ext3/ext4 read-only mount.  Every expected value comes from host
# mke2fs/debugfs/dumpe2fs, and every mutator must return the exact EROFS
# errno; see docs/FILESYSTEM.md.
test-ext4: $(BIOS_IMG) ffs2-tools
	@echo "== ext2/ext3/ext4 read-only mount test (ATA, e2fsprogs fixtures)"
	@set -eu; python3 tests/fs/ext4_ro_test.py
	@echo "== ext2/ext3/ext4 read-write test (e2fsck + debugfs verified)"
	@set -eu; python3 tests/ext4/ext4_rw_test.py

# exFAT read/write matrix.  Real mkfs.exfat fixtures are populated through the
# host Linux driver; a host patcher makes one contiguous and one fragmented
# file and a VDL < DataLength file, then fsck.exfat -n is the pre-boot oracle.
# After the guest run fsck.exfat -n and an independent host reader verify the
# mutations.  The read, dirty and corrupt controls plus the boot image are
# SHA-256 compared before/after.
test-exfat: $(BIOS_IMG) ffs2-tools
	@echo "== exFAT read + read-write test (ATA, exfatprogs fixtures)"
	@set -eu; python3 tests/fs/exfat_test.py

# NTFS read-only mount.  The fixtures are built with host mkfs.ntfs and
# ntfs-3g; every expected byte/name/size/time comes from ntfscat/ntfsls/
# ntfsinfo and the raw boot sector.  The probe is injected into the boot
# image's FFS2 partition, so this target needs a custom boot image.
test-ntfs: $(BIOS_IMG) ffs2-tools
	@echo "== NTFS read-only mount test (ATA, ntfs-3g fixtures)"
	@set -eu; QEMU_SLOTS=1 python3 tests/ntfs/ntfs_test.py

test-4kn: $(BIOS_IMG) ffs2-tools
	@echo "== 4Kn logical-sector GPT/MBR + FAT32/FFS2 test (q35 NVMe)"
	@set -eu; python3 tests/fs/4kn_test.py

# FAT12/FAT16 read matrix plus the full write matrix for all three FAT
# widths.  The read half builds real mkfs.vfat images at 512-byte and
# 4096-byte BPB sectors, host fsck.vfat/mdir/mtype oracles, a >=200-entry
# directory, LFN, non-zero-offset reads, EROFS on read-only mounts,
# corrupt-geometry negatives and a FAT32 control (BIOS + UEFI, 512-byte IDE
# + 4Kn NVMe).  The write half creates/writes/appends/truncates/LFNs/
# renames/mkdirs/rmdirs/unlinks and fills a FAT12 volume to ENOSPC on FAT12,
# FAT16 and FAT32, remounts each image to prove persistence, and requires
# host `fsck.vfat -n` 0 errors plus `mdir`/`mtype` byte checks.
test-fat12-16: $(BIOS_IMG) $(UEFI_IMG) ffs2-tools
	@echo "== FAT12/FAT16 read matrix (BIOS + UEFI, 512-byte and 4Kn)"
	@set -eu; python3 tests/fat/fat12_16_test.py
	@echo "== FAT12/FAT16/FAT32 write matrix (BIOS, host fsck/mdir/mtype)"
	@set -eu; python3 tests/fat/fat_write_test.py

# VFS dynamic limits: the node cache grows past its 1024-entry initial
# allocation, and the mount table admits more than the old 8 simultaneous
# mounts.  Both are guest-level gates (BIOS, TCG).
test-vfs-dynamic: $(BIOS_IMG) ffs2-tools
	@echo "== VFS dynamic node cache (>1024 nodes) + mount table (>8 mounts)"
	@set -eu; QEMU_SLOTS=1 python3 tests/fs/vfs_dynamic_test.py

test-pkg-host:
	@echo "== .fpkg v1 builder + v2 metadata/index host tests (no QEMU)"
	@set -eu; python3 tests/pkg/pkg_host_test.py

test-pkg: test-pkg-host $(BIOS_IMG) $(UEFI_IMG) $(FFS2_IMG) hostfs
	@echo "== native pkg manager: .fpkg format, install/list/info/remove (BIOS+UEFI)"
	@set -eu; python3 tests/pkg/pkg_test.py

test-pkg-repo: test-pkg-host $(BIOS_IMG) $(FFS2_IMG) hostfs ffs2-tools
	@echo "== native pkg repository client: index, SHA-256, resolver, installed.db (BIOS/ATA/TCG)"
	@set -eu; QEMU_SLOTS=1 python3 tests/pkg/pkg_repo_test.py

test-pkg-large-read: test-pkg-host $(BIOS_IMG) hostfs ffs2-tools
	@echo "== native pkg: 245 MiB FERRPKG2 read/install across the FFS2 checksum tail (BIOS)"
	@set -eu; QEMU_SLOTS=1 python3 tests/pkg/large_read_test.py

test-irq: $(BIOS_IMG) $(UEFI_IMG)
	@echo "== IOAPIC + MSI/MSI-X test (BIOS and UEFI, q35 NVMe, TCG)"
	@set -eu; python3 tests/irq/irq_test.py --mode both

# Platform layer a real machine needs before a GPU driver can work: PCIe
# ECAM/extended config/SR-IOV, MSI at scale, and a live VT-d translation
# domain whose revocation faults a real device DMA.  Boots q35 with
# -device intel-iommu plus a PCIe hierarchy, and once more with no IOMMU to
# prove the platform layer degrades to CF8/untranslated DMA honestly.
test-platform: $(BIOS_IMG) $(UEFI_IMG)
	@echo "== platform: PCIe/ECAM, MSI storm/affinity, VT-d isolation (BIOS+UEFI, TCG)"
	@set -eu; QEMU_SLOTS=1 python3 tests/platform/platform_test.py --mode both

# SMP M1: boot the same images with an explicit -smp count, prove every CPU
# runs marked kernel work and that an IPI/TLB shootdown is acknowledged, then
# (by default) re-run the single-CPU regression suites.  QEMU is sequential:
# tests never share a serial socket or a disk image.
SMP_CPUS ?= 4
SMP_REGRESS ?= 1
test-smp: $(BIOS_IMG) $(UEFI_IMG)
	@echo "== SMP M1 bring-up: -smp 1 and -smp $(SMP_CPUS), BIOS + UEFI (TCG)"
	@set -eu; python3 tests/smp/smp_test.py --image $(BIOS_IMG) --smp 1 \
	    --log $(BUILD)/smp1-bios.log
	@set -eu; python3 tests/smp/smp_test.py --image $(BIOS_IMG) --smp $(SMP_CPUS) \
	    --log $(BUILD)/smp$(SMP_CPUS)-bios.log
	@set -eu; python3 tests/smp/smp_test.py --image $(UEFI_IMG) --mode uefi \
	    --smp $(SMP_CPUS) --log $(BUILD)/smp$(SMP_CPUS)-uefi.log
	@if [ "$(SMP_REGRESS)" = "1" ]; then \
	    echo "== SMP regression: stock -smp 1 suites"; \
	    $(MAKE) test && \
	    $(MAKE) test-threads && \
	    $(MAKE) test-linux && \
	    $(MAKE) test-ptyjob && \
	    $(MAKE) test-wayland-native && \
	    $(MAKE) verify; \
	else \
	    echo "SMP_REGRESS=0: skipping make test/test-threads/test-linux/test-ptyjob/test-wayland-native/verify"; \
	fi
	@echo "SMP M1 PASS"

test-gui: $(BIOS_IMG)
	@echo "== desktop test (BIOS)"
	@set -eu; python3 user/gui/test_gui.py \
	    --image $(BIOS_IMG) --mode bios

test-gui-uefi: $(UEFI_IMG)
	@echo "== desktop test (UEFI)"
	@set -eu; \
	if [ ! -f $(OVMF_CODE) ] || [ ! -f $(OVMF_VARS) ]; then \
	    echo "error: OVMF not found at $(OVMF_CODE)" >&2; \
	    echo "       install 'ovmf' (Debian) or 'edk2-ovmf' (Arch)" >&2; \
	    exit 1; \
	fi; \
	python3 user/gui/test_gui.py \
	    --image $(UEFI_IMG) --mode uefi

# Documentation consistency: relative links resolve and no source/doc comment
# still points at a document that was removed in the consolidation.
check-docs:
	@python3 tools/check_docs.py

# Structural check of a built image: MBR, partition table, kernel placement
# and ESP contents.  One line per check, non-zero exit on any failure.
verify: $(BIOS_IMG) $(UEFI_IMG)
	@set -eu; ./tools/verify_image.sh $(BIOS_IMG) $(KERNEL_BIN) $(ESP_IMG)
	@set -eu; ./tools/verify_image.sh $(UEFI_IMG) $(KERNEL_BIN) $(ESP_IMG)

# ---- GUI helpers ---------------------------------------------------------
# `make gui` boots /bin/desktop and saves a validated framebuffer screenshot.

gui: $(BIOS_IMG) $(INITRD)
	@set -eu; \
	if [ ! -f $(DESKTOP_ELF) ]; then \
	    echo "error: $(DESKTOP_ELF) is missing (it ships in user/programs/desktop.rs);" >&2; \
	    echo "       see $(BUILD)/user-build.log" >&2; \
	    exit 1; \
	fi; \
	printf 'send:gui\nsleep:3\n' > $(BUILD)/gui-cases.txt; \
	python3 tools/test_qemu.py --image $(BIOS_IMG) \
	    --commands $(BUILD)/gui-cases.txt \
	    --log $(BUILD)/gui.log --screenshot $(BUILD)/gui.ppm; \
	if command -v convert >/dev/null 2>&1; then \
	    convert $(BUILD)/gui.ppm $(BUILD)/gui.png && echo "wrote $(BUILD)/gui.png"; \
	elif command -v ffmpeg >/dev/null 2>&1; then \
	    ffmpeg -loglevel error -y -i $(BUILD)/gui.ppm $(BUILD)/gui.png \
	        && echo "wrote $(BUILD)/gui.png"; \
	else \
	    echo "wrote $(BUILD)/gui.ppm (install ImageMagick or ffmpeg for PNG)"; \
	fi

# Post-boot screenshot of the shell (works with or without a desktop).
screenshot: $(BIOS_IMG)
	@set -eu; \
	printf 'uname\nexpect:(?i)ferrum\n' > $(BUILD)/screenshot-cases.txt; \
	python3 tools/test_qemu.py --image $(BIOS_IMG) \
	    --commands $(BUILD)/screenshot-cases.txt \
	    --log $(BUILD)/screenshot.log --screenshot $(BUILD)/screenshot.ppm; \
	if command -v convert >/dev/null 2>&1; then \
	    convert $(BUILD)/screenshot.ppm $(BUILD)/screenshot.png \
	        && echo "wrote $(BUILD)/screenshot.png"; \
	elif command -v ffmpeg >/dev/null 2>&1; then \
	    ffmpeg -loglevel error -y -i $(BUILD)/screenshot.ppm $(BUILD)/screenshot.png \
	        && echo "wrote $(BUILD)/screenshot.png"; \
	else \
	    echo "wrote $(BUILD)/screenshot.ppm"; \
	fi

# ---- housekeeping --------------------------------------------------------
# clean keeps sources, docs and logs but removes generated binaries/images.
# distclean additionally drops cargo's target directory and all of build/.

clean:
	@set -eu; \
	rm -f "$(KERNEL_BIN)" "$(INITRD)" "$(INITRD_STAMP)" "$(STAGE1)" "$(STAGE2)" "$(ESP_IMG)" \
	      "$(BIOS_IMG)" "$(UEFI_IMG)" "$(FFS2_IMG)" "$(FFS2_TOOLS_STAMP)" "$(BOOT_STAMP)" "$(BUILD)/"*.tmp; \
	rm -rf "$(BUILD)/user" boot/uefi/obj; \
	rm -f "$(UEFI_LOADER)"; \
	echo "clean: removed generated binaries and images"

distclean: clean
	@set -eu; \
	rm -rf "$(KERNEL_DIR)/target" "$(BUILD)"; \
	echo "distclean: removed kernel/target and build/"

# ---- help ----------------------------------------------------------------
help:
	@echo "FerrumOS build targets"
	@echo
	@echo "  make all           build userland, initrd, kernel, loaders, 2 disk images"
	@echo "  make image         just the disk images (implies the rest)"
	@echo "  make kernel        cargo build + objcopy -> build/kernel.bin"
	@echo "  make bios          gcc/ld stage1+stage2"
	@echo "  make uefi          clang/lld-link BOOTX64.EFI"
	@echo "  make esp           64 MiB FAT32 ESP with BOOTX64.EFI + kernel.bin"
	@echo "  make ffs2-inspect  read/inspect/fsck the default FerrumFS2 image"
	@echo "  make run           boot build/ferrum-bios.img (KVM if usable)"
	@echo "  make run-uefi      boot build/ferrum-uefi.img with OVMF"
	@echo "  make test          harness selftest + BIOS + UEFI serial suites"
	@echo "  make test-bios     BIOS suite only   (build/test-bios.log)"
	@echo "  make test-uefi     UEFI suite only   (build/test-uefi.log)"
	@echo "  make test-selftest harness selftest against a mock guest"
	@echo "  make test-net      network end-to-end test (e1000, ping, HTTP, DNS)"
	@echo "  make test-net-maturity  SACK/keepalive/cork/PMTU/options + loss injector"
	@echo "  make test-net-ab    before/after throughput + latency table"
	@echo "  make test-dhcp6     DHCPv6 stateful address + renewal"
	@echo "  make test-net-e1000e  network end-to-end test on QEMU 82574L/e1000e"
	@echo "  make test-net-msix  e1000e MSI-X + checksum offload (BIOS+UEFI)"
	@echo "  make test-net-rtl8139 network end-to-end test on QEMU RTL8139 (BIOS+UEFI)"
	@echo "  make test-net-vlan  two NICs + 802.1Q VLAN DHCP/ARP/isolation (BIOS+UEFI)"
	@echo "  make test-net-link  QMP set_link down/up + DHCP recovery (e1000e/virtio)"
	@echo "  make test-settings settings CLI/store + reboot persistence (BIOS)"
	@echo "  make test-vfs-tools  chmod/chown/ln/stat + FFS2 metadata (BIOS)"
	@echo "  make test-virtio-blk virtio 1.0 modern blk + FFS2 512/4Kn (BIOS+UEFI)"
	@echo "  make test-virtio-net virtio 1.0 modern net DHCP/ping/HTTP (BIOS+UEFI)"
	@echo "  make test-virtio     both virtio driver suites"
	@echo "  make test-ipv6     IPv6 ::1 ICMPv6/UDP/TCP + AF_INET6 sockets"
	@echo "  make test-ipv4-frag IPv4 fragment/reassembly self-test + 4000-byte slirp ping"
	@echo "  make test-fs       FFS2 link/mount/FAT32 + AHCI/NVMe tests"
	@echo "  make test-ffs2     FerrumFS2 read-only + kernel read-write/crash tests"
	@echo "  make test-largefile FerrumFS2 >256 MiB file + snapshot COW/delete test"
	@echo "  make test-ffs2-rw  FerrumFS2 kernel read-write + COW crash test"
	@echo "  make test-ffs2-snap FerrumFS2 persistent snapshot test"
	@echo "  make test-ffs2-perf FFS2 1.5 GiB commit-latency benchmark (opt-in)"
	@echo "  make test-fs-ahci  AHCI/NVMe scratch mount + negative FAT32 tests"
	@echo "  make test-ext4     ext2/ext3/ext4 read-only + read-write (e2fsck/debugfs)"
	@echo "  make test-exfat    exFAT read + read-write (exfatprogs/fsck.exfat)"
	@echo "  make test-ntfs     NTFS read-only mount (ntfscat/ntfsls/ntfsinfo fixtures)"
	@echo "  make test-4kn      4Kn NVMe GPT/MBR + 4K-BPB FAT32 + 4K-block FFS2"
	@echo "  make test-fat12-16 FAT12/FAT16 read + all-width write matrix (BIOS+UEFI)"
	@echo "  make test-pkg-host .fpkg builder + metadata/index tests (host only)"
	@echo "  make test-pkg      native .fpkg install/list/info/remove (BIOS+UEFI)"
	@echo "  make test-pkg-repo local repository client, SHA-256, resolver, installed.db (BIOS)"
	@echo "  make test-irq      IOAPIC ISA routes + NVMe MSI-X + polled fallback (BIOS/UEFI)"
	@echo "  make test-smp      SMP M1: -smp 1/$(SMP_CPUS) BIOS+UEFI, IPI/TLB evidence, 1-CPU regressions"
	@echo "  make test-linux    native static Linux ELF + glibc ABI test"
	@echo "  make test-abi-matrix  exact 386/368/18 dispatch counts + full probe coverage"
	@echo "  make test-linux-xproc-scm  parent->child SCM_RIGHTS socket fd (BIOS)"
	@echo "  make test-kexec    real FerrumOS kexec handover + dcookie/sysfs gate"
	@echo "  make test-modules  load/exercise/unload a real ET_REL /dev module (BIOS)"
	@echo "  make test-linux-fault-signal  user #PF/#UD/#DE -> SIGSEGV/SIGILL/SIGFPE + group kill"
	@echo "  make test-uffd     userfaultfd missing mode COPY/ZEROPAGE + signals (BIOS+UEFI)"
	@echo "  make test-aslr     Linux ASLR M1: stack/mmap/PIE/ld.so + ADDR_NO_RANDOMIZE"
	@echo "  make test-bash-plugins real dynamic bash + ELF loadable builtin (BIOS/UEFI)"
	@echo "  make test-zsh-module real zsh 5.9 + zmodload ELF module (BIOS/UEFI)"
	@echo "  make test-ptyjob   controlling terminal + job control (PTY, BIOS)"
	@echo "  make test-nativepty native PTY/termios/job control (BIOS+UEFI)"
	@echo "  make test-dash-job interactive dash job control through a PTY"
	@echo "  make test-evdev    /dev devtmpfs + Linux evdev input (QMP)"
	@echo "  make test-drm      virtio-gpu KMS M1: master/auth, caps, planes, screendump"
	@echo "  make test-gpu      GPU M1: feature/capset probe, GEM, virgl 3D clear/readback"
	@echo "  make test-egl      Mesa softpipe EGL/GLES2 + GBM + render node + wl_shm"
	@echo "  make test-virgl    Mesa virgl 3D EGL/GLES2 + host pixel readback"
	@echo "  make test-gpu-hw   native AMD/NVIDIA driver suite + guest enumeration"
	@echo "  make test-egl-gbm  Mesa virgl EGL/GBM -> ADDFB2 direct scanout + QEMU trace"
	@echo "  make test-dmabuf   GBM/EGL -> linux-dmabuf -> compositor PRIME import -> scanout"
	@echo "  make test-gl-clients  real Xwayland GLX glxinfo/glxgears + GTK3/4 GL (QMP)"
	@echo "  make test-audio    Intel HDA mixer: 3 clients, ioctls + QEMU WAV capture"
	@echo "  make test-audio-alsa  /dev/snd ALSA UAPI + real libasound + WAV volume check"
	@echo "  make test-audio-mmap  ALSA mmap playback: snd_pcm_mmap_writei + REWIND/FORWARD"
	@echo "  make test-audio-session  DM -> PAM/logind uid 1000, libpulse+libasound, WAV"
	@echo "  make test-pulse    native PulseAudio server + real libpulse + WAV check"
	@echo "  make test-dbus     native D-Bus M1 broker/CLI/service/selftest (BIOS/UEFI)"
	@echo "  make test-dbus-full  libdbus-1 + native clients, activation, notifications (BIOS)"
	@echo "  make test-dbus-glib  real gdbus call/introspect/monitor + activated GLib service (BIOS)"
	@echo "  make test-dbus-services  session/system buses, policy, GDBus, desktop services (BIOS)"
	@echo "  make test-dbus-desktop   NetworkManager/UPower/Accounts/PolicyKit/portal (BIOS+UEFI)"
	@echo "  make test-threads  Linux pthreads (clone/futex/TLS)"
	@echo "  make test-pipe     pipe wait-queue gate + legacy/waitq benchmark"
	@echo "  make test-waitq    pinned wait queues: PTY/AF_UNIX wake/cancel (BIOS+UEFI)"
	@echo "  make bench-ipc-waitq  PTY/AF_UNIX waitq vs legacy, same boot"
	@echo "  make test-nativeapi native open flags/write/seek/fstat/links (BIOS+UEFI)"
	@echo "  make test-nativeabi native AF_UNIX/SCM_RIGHTS/memfd/DRM/evdev/poll (BIOS+UEFI)"
	@echo "  make test-nativedyn native static-PIE/shared-library loader + ABI benchmark (BIOS+UEFI)"
	@echo "  make test-nativefork native fork/COW/native threads (BIOS+UEFI)"
	@echo "  make test-fonts    font licenses, families and fontconfig aliases (host)"
	@echo "  make test-abi-perf native ABI M1: vDSO clock + readv/writev (BIOS)"
	@echo "  make test-exec     native in-place exec + argv/envp/CLOEXEC (BIOS+UEFI)"
	@echo "  make test-native-linux native parent -> Linux child bridge (BIOS+UEFI)"
	@echo "  make bench-pipe    3x interleaved pipe latency/throughput benchmark"
	@echo "  make test-security security regression (K-01..K-04)"
	@echo "  make test-auth     login/su/passwd + native/POSIX prompts (PTY, BIOS+UEFI)"
	@echo "  make test-pam      libpam.so.0 modules + real PAM client + shadow change (BIOS)"
	@echo "  make test-pam-session  PAM ABI + C client + real DM + logind (BIOS + UEFI)"
	@echo "  make test-dm       graphical display manager greeter/session/logout (BIOS, QMP)"
	@echo "  make test-dm-hyprland  DM -> installed Hyprland .fpkg -> logout -> poweroff (BIOS, QMP)"
	@echo "  make test-quickshell   QuickShell + end-4 layer-shell panels on the native compositor"
	@echo "  make test-dm-sway  DM -> installed Sway/GTK .fpkg -> logout -> poweroff (BIOS, QMP)"
	@echo "  make test-dm-gnome DM -> installed GNOME 46 .fpkg -> virgl login -> desktop use -> poweroff (BIOS, QMP)"
	@echo "  make test-dm-plasma DM -> installed Plasma 5.27 .fpkg -> KWin nested -> poweroff (BIOS, QMP)"
	@echo "  make test-dm-sddm  SDDM-class typed login -> Sway/GTK session -> logout (BIOS, QMP)"
	@echo "  make test-sddm-full packaged SDDM + Breeze theme, two accounts, remembered session (BIOS, QMP)"
	@echo "  make test-gdm-full  packaged GDM-shaped greeter (separate package) (BIOS, QMP)"
	@echo "  make test-dm-x11   display-manager X11 session via rootless Xwayland (BIOS, QMP)"
	@echo "  make test-de-hyprland  Hyprland/Aquamarine nested wl_shm session (.fpkg, QMP)"
	@echo "  make test-firefox-window      real Firefox about:blank Wayland window (M1)"
	@echo "  make test-firefox-window-page real Firefox local page inside the Wayland window"
	@echo "  make test-firefox-window-audio sandboxed page audio through native PulseAudio + HDA"
	@echo "  make test-firefox-audio-headless headless real WAV through native PulseAudio (in-process cubeb, QEMU WAV; no sandbox claim)"
	@echo "  make test-firefox-window-nss guest cert9.db/key4.db used for mutual TLS"
	@echo "  make test-firefox-log-evidence  Gecko-log evidence pipeline (host, no QEMU)"
	@echo "  make test-usb      xHCI + USB HID keyboard/mouse end-to-end test"
	@echo "  make test-usb-storage xHCI BOT mass storage: FAT32/GPT/4Kn/2.25TiB"
	@echo "  make test-usb-hub  xHCI hub topology, HID/storage behind hubs, hotplug"
	@echo "  make test-usb3     xHCI USB 3.x SuperSpeed descriptors, port state and BOT"
	@echo "  make test-wifi      AR9271 M0 parser/firmware + no-device boot (BIOS+UEFI)"
	@echo "  make test-net-sockets Linux AF_INET TCP poll/select"
	@echo "  make test-tcp-server AF_INET listen/accept/UDP bind + hostfwd"
	@echo "  make test-tcp-m4   RFC 7323 window scaling + TIME_WAIT 2MSL"
	@echo "  make test-nativejs native Boa JS (M0/M1/M2, i440fx)"
	@echo "  make test-shell    native POSIX shell core vs dash oracle (i440fx)"
	@echo "  make test-shelljobs native sh -i job control on a PTY (BIOS+UEFI)"
	@echo "  make test-shell-edit native sh -i line editor + persistent history (BIOS+UEFI)"
	@echo "  make test-userland basic native tools + nano-like editor TUI (PTY, BIOS+UEFI)"
	@echo "  make test-larp     live system report behind the README LARP section (BIOS+UEFI)"
	@echo "  make test-status   live system status: usage, network, sessions, audit (BIOS+UEFI)"
	@echo "  make test-tui      animated flex + interactive htop through PTYs (BIOS+UEFI)"
	@echo "  make test-flex-opentui  optional OpenTUI Rust flex via Linux ABI (needs OPENTUI_LIB_DIR)"
	@echo "  make test-cwd      native cwd/relative-path ABI (PTY, BIOS+UEFI)"
	@echo "  make test-name-max 255-byte VFS names: exact list/read, 256 refused (BIOS+UEFI)"
	@echo "  make sdk           build the native C/C++/Rust SDK sysroot + samples"
	@echo "  make test-sdk      host SDK gate: ELF/ABI, syscall table, no Linux surface"
	@echo "  make test-sdk-guest run SDK samples on BIOS + UEFI (native syscalls)"
	@echo "  make sdk-musl      full ISO C/POSIX + libc++ runtime (musl port)"
	@echo "  make sdk-rust      native Rust target core/alloc + ferrum crate"
	@echo "  make sdk-tcc       build the in-guest C compiler (TinyCC)"
	@echo "  make test-sdk-cc   compile and run C programs inside FerrumOS (BIOS+UEFI)"
	@echo "  make test-sdk-full-runtime musl ISO C/POSIX + libc++ + pthreads in the guest"
	@echo "  make test-sdk-rust-std Rust std (Vec/String/HashMap/thread/fs) in the guest"
	@echo "  make test-sdk-full subset + full runtime + in-guest compiler + Rust std"
	@echo "  make gcc-pie         build host-PIE GCC 13.3.0 (ET_DYN cc1/cc1plus)"
	@echo "  make toolchain-image stage GCC, Clang/LLVM, Python, Node and rustc volumes"
	@echo "  make test-toolchain  in-guest GCC/Clang/LLVM/Python/Node/Rust/native (BIOS+UEFI)"
	@echo "  make test-cli-agents pinned Node 22 + Claude Code, PTY, TLS (BIOS+UEFI)"
	@echo "  make test-cli-agents-bios  the same gate on BIOS only"
	@echo "  make test-cli-agents-uefi  the same gate on UEFI only"
	@echo "  make toolchain-pkg   build the self-contained .fpkg layers"
	@echo "  make test-toolchain-pkg install them into an empty FFS2 and compile"
	@echo "  make test-toolchain-guest full .fpkg closure on BIOS + UEFI (C11/C++17/Rust/Python/Node)"
	@echo "  make toolchain-gcc-pkg  standalone GCC 13.3.0 FERRPKG2 package"
	@echo "  make toolchain-pkg-volumes one FERRPKG2 toolchain package + repo/target FFS2"
	@echo "  make test-toolchain-package install it into fresh FFS2, verify + compile/run"
	@echo "  make test-toolchain-full the whole toolchain lane (SDK + both package paths)"
	@echo "  make test-svcd     native service supervisor + svc CLI (BIOS+UEFI)"
	@echo "  make test-dom      Boa DOM -> browser render + PNG"
	@echo "  make test-wayland  minimal wl_shm/xdg compositor protocol test (BIOS)"
	@echo "  make test-mmap-arena native mmap arena reclaim/refill exhaustion probe (BIOS)"
	@echo "  make test-libwayland real libwayland-client wl_shm test (BIOS)"
	@echo "  make test-wayland-native native-ABI compositor + libwayland client (BIOS)"
	@echo "  make test-x11     Xwayland rootless + real Xlib probe/xeyes pixels (BIOS)"
	@echo "  make test-x11-apps  packaged X11 apps: xterm/xclock/xcalc/xlogo/GLX (BIOS+UEFI)"
	@echo "  make x11-artifacts fetch/stage pinned Xwayland + X11 runtime"
	@echo "  make test-wayland-tiling opt-in master/stack tiling, workspaces, floating (BIOS)"
	@echo "  make test-wayland-desktop desktop protocols, multi-output, layer-shell, frame clock"
	@echo "  make test-wayland-clipboard Wayland text selection handoff + desktop Notes copy/paste"
	@echo "  make full-image    build the all-in-one SDDM + all sessions + Firefox image"
	@echo "  make test-full-image SDDM autostart -> session list -> PAM login smoke (BIOS/QMP)"
	@echo "  make test-desktop  native desktop toolkit/shell + QMP pixels/input (BIOS)"
	@echo "  make test-de       .fpkg session/DE install + Sway/GTK3 session (BIOS)"
	@echo "  make test-gui-shell  boot shipped image, type gui, require desktop pixels (BIOS)"
	@echo "  make test-console-drm  console text on the virtio-gpu scanout + gui handoff (BIOS)"
	@echo "  make test-uptime   panel + Settings uptime vs the kernel clock (BIOS)"
	@echo "  make test-launcher-cycles desktop launcher-cycle arena regression (BIOS)"
	@echo "  make test-settings-gui native Settings window: store/netctl apply + QMP (BIOS)"
	@echo "  make test-browser-desktop  desktop-launched native browser xdg_toplevel (BIOS)"
	@echo "  make test-browser  graphical browser, HTTP page, screenshots"
	@echo "  make test-browser-boa  Boa page scripting in the initrd /bin/browser"
	@echo "  make test-browser-css  external <link rel=stylesheet> fetch + cascade"
	@echo "  make test-browser-tls  HTTPS pages, certificate/hostname failures"
	@echo "  make test-browser-native  native DOM/CSS/JS engine + flex/events/timers (BIOS)"
	@echo "  make test-webview  native webview component: file/HTTP, input, clipboard, JS bridge (BIOS)"
	@echo "  make test-browser-native-abi  static native ELF, no Blitz/GTK/Linux deps"
	@echo "  make test-browser-http2 HTTP/2 ALPN, HPACK, redirects, fallback, malformed frames"
	@echo "  make test-browser-img browser PNG decode/paint (colour types, file://, bad input)"
	@echo "  make test-gui      desktop end-to-end test (BIOS, needs KVM for speed)"
	@echo "  make test-gui-uefi desktop end-to-end test (UEFI, needs OVMF)"
	@echo "  make verify        check image layout and ESP contents"
	@echo "  make check-docs    check relative doc links and removed-doc references"
	@echo "  make screenshot    boot BIOS image, save build/screenshot.ppm"
	@echo "  make gui           boot + start the desktop, save build/gui.png"
	@echo "  make clean         remove generated binaries and images"
	@echo "  make distclean     also remove kernel/target and build/"
	@echo
	@echo "Variables: QEMU=$(QEMU)  DISK_MB=$(DISK_MB)  ESP_MB=$(ESP_MB)  FS_MB=$(FS_MB)"
	@echo "Default /disk: FerrumFS2 ($(FFS2_IMG)); no other data format"
