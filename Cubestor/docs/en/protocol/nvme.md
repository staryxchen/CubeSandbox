# NVMe-oF TCP

One NQN per volume — namespace ID is fixed at 1.

The NVMe frontend maps block commands onto a volume's byte range using NVMe over Fabrics over TCP: connections exchange transport parameters first, then commands and bidirectional data. It defaults to `127.0.0.1:4420`, accepts loopback only, and defaults to 4 I/O queues.

Each subsystem NQN maps to one existing volume with a single namespace (`nsid = 1`). Multiple namespaces, reservations, and partitioning are out of scope.

Header digests and data digests are not enabled; an `ICReq` requesting digests fails the handshake. Unsupported PDU types close the connection.

Maximum in-capsule or H2C/C2H data segment size is 128 KiB. Data transfers use in-capsule SGLs.

## Subsystem NQNs

| NQN | Purpose |
| --- | --- |
| `nqn.2014-08.org.nvmexpress.discovery` | Discovery controller |
| `nqn.2026-11.io.cubestor:<export>` | Single export where `<export>` is the volume name |

If the volume name cannot form a valid NQN, `attach` fails immediately. Discovery and I/O controllers connect separately. Each I/O controller exposes `nsid = 1` for that export.

On `overlay`, `cubestorcli attach` prepares the local layer first and connects directly through `/dev/nvme-fabrics` without invoking external `nvme-cli`. `--reconnect-delay`, `--ctrl-loss-tmo`, `--keep-alive-tmo`, and `--io-queues` map to `reconnect_delay`, `ctrl_loss_tmo`, `keep_alive_tmo`, and `nr_io_queues`. `--readonly` sets `BLKROSET` once the namespace appears. Detach disconnects the controller via sysfs `delete_controller`.

## Fabrics and controller properties

Connect commands use Fabrics capsules. Property reads return implemented controller registers. Property writes accept only `CC` (offset `0x14`) to set `EN` and transition to ready; other property writes return Invalid Field.

Control workers use nonblocking socket I/O for handshakes and Admin messages. At most `accept-queue` plus the number of control workers can be handshaking at once. The 30-second handshake deadline starts when the server accepts the connection and includes time waiting for a worker. A handshake can expire before a worker reads the first message. An in-progress backend open cannot be interrupted; its result is discarded if it returns after the deadline.

Active concurrent controllers are capped by `max-controllers` (default `256`, valid range `1..=65534`). Excess Admin Connect requests are rejected with `CTRL_BUSY` (`0x181 | 0x4000`) before opening the volume backend.

`cubestorcli attach` passes `keep_alive_tmo=120` (seconds) to the kernel unless overridden with `--keep-alive-tmo`. During detach, Linux stops sending Keep Alive commands before removing block devices and sending the final controller shutdown command. The longer timeout reduces the risk of premature disconnects during concurrent detaches, but can delay detection of an unresponsive host.

The negotiated `KATO` controls the Keep Alive timeout. Passing `0` on Connect or Set Features (FID `0x0F`) does not disable Keep Alive: the server applies a fallback of `60_000` ms (60 s), and values above `600_000` ms (600 s) are clamped to `600_000` ms (Linux may also replace a CLI value of `0` with the kernel default for non-discovery controllers). Get Features (FID `0x0F`) reports the effective non-zero KATO. Receiving commands updates controller activity. If a complete command capsule is waiting on an I/O socket of an otherwise expired controller, the check allows up to one additional KATO interval. Peeking neither consumes the command nor refreshes activity; a partial capsule does not qualify. Expiry closes the controller and its I/O queues.

A one-second timer schedules handshake, Keep Alive, and H2C transfer stall timeout checks. If all control workers are blocked opening volumes, timeout checks and the release of unrelated controllers' volume locks can be delayed.

## Supported Admin commands

| Opcode | Command | Behavior |
| --- | --- | --- |
| `0x02` | Get Log Page | See table below |
| `0x06` | Identify | See table below |
| `0x09` | Set Features | See table below |
| `0x0A` | Get Features | See table below |
| `0x0C` | Asynchronous Event Request | Accepted and kept pending (no events emitted) |
| `0x18` | Keep Alive | Succeeds and refreshes activity timer |

Other admin opcodes return Invalid Opcode with Do Not Retry.

Identify (`CNS`):

| CNS | Result |
| --- | --- |
| `0x00`, `nsid = 1` | Identify Namespace (I/O controllers only) |
| `0x01` | Identify Controller |
| `0x02` | Active namespace ID list (`[1]`) |
| `0x03`, `nsid = 1` | Namespace Identification Descriptor containing the export name |

Get Log Page (`LID`):

| LID | Result |
| --- | --- |
| `0x70` | Discovery log (discovery controller only); one entry per export NQN |
| `0x01`, `0x02`, `0x03`, `0x04` | Error, SMART, Firmware, Changed Namespace — returns zero page |
| Other | Invalid Log Page |

Set / Get Features (`FID`):

| FID | Behavior |
| --- | --- |
| `0x07` Number of Queues | Non-discovery only; capped to `min(online CPUs, threads)` (max 128), Get returns granted count |
| `0x0F` Keep Alive Timer | Set updates KATO (`0` falls back to `60_000` ms, clamped to at most `600_000` ms); Get returns the effective non-zero value |
| `0x06` Volatile Write Cache | Get returns `1`; Set succeeds without changing volume flush durability rules |
| `0x0B` Async Event Config | Get returns `0`; Set succeeds |
| `0x81` | Set succeeds with no host-visible state |

Other features return Feature Not Changeable.

## Supported I/O commands

`nsid` must be `1`. LBA size equals the volume `block_size`. Ranges past volume end return LBA Out of Range.

| Opcode | Command | Behavior |
| --- | --- | --- |
| `0x00` | Flush | Flushes accepted writes for the volume |
| `0x01` | Write | Data from in-capsule or H2C; length must match or returns Data Transfer Error |
| `0x02` | Read | C2H data segmented in up to 128 KiB chunks |
| `0x08` | Write Zeroes | Marks range as explicit zeroes |

Writes, write-zeroes, and mutating commands on read-only connections return a read-only error. Backend ENOSPC maps to Namespace Insufficient Capacity.

Multi-chunk H2C transfers enforce strict sequential chunk offsets (`offset == filled`), non-empty non-final chunks, and overflow-safe length bounds; any violation immediately clears the pending write buffer and closes the connection. In-flight H2C writes that make no progress for 30 seconds are evicted during the 1-second timer scan, releasing their pending buffers and closing the I/O connection.

## Unsupported features

The following return Invalid Opcode / Invalid Field or are rejected during handshake:

- Dataset Management, Compare, Verify, Write Uncorrectable, Copy, Zone commands
- Reservations
- Multiple namespaces and namespace management (Attach / Detach / Create / Delete NS)
- Firmware download/commit, Format, Crypto Erase, Sanitize, Device Self-test
- Directives and PRP transfers (SGL only)
- Header digests, data digests, TLS, RDMA, Fibre Channel
- Non-loopback listen addresses
- Mapping multiple namespaces onto one controller

Configured `io-queues` (default 4, static range `1..=128`) sets the default queue count for `cubestorcli attach` when `--io-queues` is omitted; passing `--io-queues` overrides it per attachment. The target caps `Set Features` grants to `min(online CPUs, threads)` (at most 128).
