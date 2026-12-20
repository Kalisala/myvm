# Phase 5 decisions

Written 2026-12-20, branch `docker-desktop`. This records what Phase 5 does and does not build, and why.

## 5a. Sound: built

The VMM already has an Intel HDA device (`audio = true` in the VM's `vm.toml`). The guest kernel has `snd-hda-intel`.
Phase 5a puts a PulseAudio-compatible server in the desktop image and gives GUI app containers its socket. See
`docs/phase5a-results.md`.

## 5b. Shared folders: 9P over TCP through the NAT gateway

Decision: serve the host folder with a 9P2000.L server in the host process (`crates/p9`, Phase 5b-1) and mount it in
the engine VM with `mount -t 9p -o trans=tcp,...`. The guest kernel ships `9p.ko` and `9pnet`, but no `virtio`
transport is usable (see 5c), so TCP is the only transport. The guest reaches the host at the NAT gateway address,
which the NAT maps to `127.0.0.1`.

Why not the alternatives:

- **virtiofs**: needs the virtio transport and a FUSE daemon on the host. Neither exists.
- **cifs/SMB**: the guest has no `cifs.ko`, and Windows SMB would need credentials and the firewall.
- **NFS**: the guest has NFS modules, but Windows has no NFS server on Home/Pro editions.
- **Copying files** (the archive API) already works for single files and folders (the dock's Files window). It is
  not a live share.

Safety: the server takes a token in `aname`, accepts loopback peers only, refuses symlinks and reparse points, and
confines every path to the shared root (`docs/phase5b1-results.md`).

## 5c. virtio-gpu and a GPU-accelerated viewer: not built

Decision: not built in this effort. Reasons:

1. **The VMM has no virtio transport at all.** Devices are ISA/PCI emulations (Bochs display, HDA, AHCI and NVMe storage, e1000e NIC,
   xHCI). virtio-gpu needs a virtio-pci transport (config space, virtqueues, MSI-X or INTx routing, feature
   negotiation) before the first command can be handled. That is a new device model, not an extension of one.
2. **2D virtio-gpu would not make the desktop faster.** The Bochs framebuffer already moves whole frames through shared
   memory. The measured cost is software GL inside the guest (Mesa llvmpipe, about 0.4 s CPU per egui repaint), which
   a 2D-only virtio-gpu does not change. Only 3D (virgl) would, and virgl needs a host-side renderer
   (ANGLE/D3D11 translation of guest OpenGL) that is a project of its own.
3. **Cost against benefit.** The responsiveness goal is met by cutting repaints (Phase 3a-2 removes the 2 s repaint
   for young containers, the dock repaints only on change) and by polling less (10 ms NAT listener tick, 16 ms idle
   renderer). The dock idles near 0.1 % CPU.
4. **A separate viewer process** (to decouple display from the VMM process) is only useful with a GPU path or remote
   display. Without them it is another copy of the frame.

What would change this decision: a measured need for hardware-accelerated apps (video, WebGL, games) in containers.
The first step then is a virtio-pci transport in `crates/devices`, with virtio-gpu 2D as the first device, and a
spike for virgl on D3D11 before committing.
