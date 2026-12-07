# llts-multipath

`llts-multipath` is the multi-medium transport for CrownLink. One session with a peer uses
several lanes at the same time:

- Wi-Fi, over TCP or UDP
- USB, over Android Open Accessory
- Bluetooth, over RFCOMM or L2CAP

The layer carries all CrownLink traffic. This includes llts packets (control, input, audio,
video and reliable data) and bulk objects (files, attachments, contact photos and clipboard
images).

The crate is sans-I/O. It does not open sockets, read files or keep a clock. The runtime gives
it frames, time and chunk bytes. It returns frames to write, timers and events.

## 1. Architecture

```
  CrownLink features (files, mirror, input, clipboard, messages, sync)
        |                                   |
   llts packets                       bulk objects
   send_packet(class, bytes)          offer_object / accept_object
        |                                   |
  +-----v-----------------------------------v------------------+
  | route    Router: one traffic class -> one or two lanes      |
  | schedule ChunkScheduler: chunks -> lanes (pull, ECF guard)  |
  | lane     Outbox per lane (strict priority) + LaneEstimator  |
  | object   ChunkLayout, ChunkBitmap, BLAKE3 subtree digests   |
  | control  postcard ControlMessage                            |
  | crypto   per-lane, per-direction ChaCha20-Poly1305 keys     |
  | wire     12-byte FrameHeader, SliceHeader, StreamFramer     |
  +---------+-------------------+-------------------+----------+
            |                   |                   |
       USB (AOA)          Wi-Fi TCP / UDP     Bluetooth RFCOMM
```

| Module | What it does |
|---|---|
| `wire` | Each frame starts with a 12-byte header: a 24-bit length, the kind, a 16-bit lane, the class, one reserved byte and a 32-bit sequence. The header is the AEAD associated data. `StreamFramer` cuts a byte stream into frames. Five frame kinds: Hello, Handshake (not sealed), Packet, Slice and Control. |
| `medium` | `Medium` uses the same byte values as ffsp, and adds L2CAP. `LaneProfile` holds the delivery mode (ordered or datagram), the frame limit and the bulk and control flags. `LaneIdAllocator`: only the initiator allocates lane ids, and an id is never issued twice. |
| `crypto` | `SessionSecret` derives one key for each lane and direction with BLAKE3 `derive_key`. An ordered lane uses an implicit nonce counter. A datagram lane sends a 32-bit sequence, extends it to 64 bits and checks it in a replay window. The hello carries the session tag in clear text, with an AEAD tag that proves the sender has the key. |
| `route` | Gives each llts packet a lane, or two lanes. Its class sets the rule. See section 1.2. |
| `lane` | `Outbox` keeps one queue for each class. `LaneEstimator` keeps the RTT, the delivery rate and the suspect state. |
| `object` | The chunk layout, bitmap, offer, resume state and BLAKE3 subtree digests. |
| `schedule` | `ChunkScheduler` and the marginal-contribution probe. See section 1.3. |
| `control` | Lane invite, request and close, ping and pong, and the object life cycle (offer, accept, decline, cancel, ack, root and done). |
| `session` | `MultipathSession` combines all the modules into one state machine. |

### 1.1 Lanes

The first lane can be Bluetooth, USB or Wi-Fi, whichever comes up first. The initiator then
sends `LaneInvite` for the other mediums on that lane. Each new lane starts with a hello. A lane
does not carry traffic until its hello opens, or, on a datagram lane, until any frame opens.

When a lane goes down, the session retires its id. Its chunks go back to the other lanes, and
the control frames that it did not write move to another lane. To reconnect a medium, invite it
again under a new id.

### 1.2 Traffic classes

| Class | Route | Outbox |
|---|---|---|
| Control | The lane that delivers first, counting its queue (STTF). Ordered lanes go first. | Strict priority. |
| Input | STTF. A copy also goes on a second lane when the best lane is a datagram lane or is suspect. | Strict priority. The oldest frames are dropped. |
| Audio | Pinned to one lane, with hysteresis: a 300 ms dwell and a margin of 25 % + 1 ms. Lanes slower than 1.25 times the class rate are not used. | Strict priority. The oldest frames are dropped. |
| Video | Pinned, the same as audio. | After audio. Data and bulk get a turn after each 128 KiB of video. The oldest frames are dropped. |
| Data | STTF. | Reliable. |
| Bulk | The chunk scheduler, never `send_packet`. | Sealed slices for about 1 ms of send time (2 KiB to 64 KiB), so an urgent frame waits at most about one slice. |

### 1.3 Objects

- The sender offers an object (length, opaque metadata of up to 4 KiB and an optional root).
  The application on the other end accepts it, can give resume state, or declines it.
- The chunk length is a power of two from 64 KiB to 1 MiB, and is about 1/64 of the object.
- There is no pre-pass over the source. The first slice of each chunk carries the chunk's BLAKE3
  subtree digest. When all chunks have been read, the sender sends `ObjectRoot`. The receiver
  folds its digests and compares the result with the sender root and with the offer root, if the
  offer has one.
- The receiver writes a verified chunk through `Output::StoreChunk`. It acknowledges the chunk
  only after the application calls `chunk_stored`.
- Resume state holds a bitmap and the digests. The sender loads the held chunks again to make
  the root. If a held chunk does not match, the root does not match and the verdict fails.

The scheduler pulls work: a lane asks for a chunk when it has room. The rules are:

- **ECF tail guard.** A slow lane takes a chunk only if it would finish that chunk before a faster
  lane could finish it after the work already on that faster lane.
- **In-flight limit.** The limit is proportional to the lane's bandwidth, with a window of
  150 ms + RTT. It is at least 2 chunks once the lane has a measurement.
- **Stall detection.** A late chunk caps the lane's estimate. The chunk goes to the front of the
  queue (XLINK), and the lane becomes suspect (CMT-PF).
- **Tail copies.** At the end of an object, an idle, faster lane gets a copy of a late chunk.
- **Probe.** The marginal-contribution probe stops a lane for a short time to measure if it
  helps. If it does not help, the probe parks the lane.
- **Radio groups.** Only one lane of each radio carries bulk: Wi-Fi and Wi-Fi Direct share one
  radio, and Bluetooth and 2.4 GHz Wi-Fi share another. `max_bulk_lanes` limits the number of
  bulk lanes.
- **Object order.** When there are several objects, the object with the fewest bytes left goes
  first.

### 1.4 Session API

`MultipathSession` uses a pull model:

- **Input:** `receive_frame`, `handle_timeout`, `send_packet`, `offer_object`, `accept_object`,
  `chunk_loaded` and `chunk_stored`.
- **Output:** `poll_transmit(lane)` gives the next sealed frame for a lane. `poll_output` gives
  events: `LaneHasData`, `LaneAuthenticated`, `LaneInvited`, `Packet`, `ObjectOffered`,
  `LoadChunk`, `StoreChunk`, `ObjectProgress` and `ObjectFinished`. `next_timeout` gives the
  time of the next timer.
- **Writer loop:** after `LaneHasData`, the lane writer calls `poll_transmit` until it returns
  `None`. A frame is sealed when the writer takes it, so the nonce order is always the wire
  order. The writer must keep a sealed frame that it could not write in full, and write the rest
  later. It must never seal the frame again.

## 2. What came from ffsp

| ffsp-protocol / fileshare-linux | llts-multipath |
|---|---|
| `medium::Channel`, `LaneProfile`, `LaneRegistry` | `medium::{Medium, LaneProfile, LaneIdAllocator}`, the same medium bytes |
| BT first, other lanes invited over it, the initiator allocates | `invite_lane` / `LaneInvite`, `bring_up_order` |
| `crypto::kdf` per-lane, per-direction keys | `SessionSecret::lane_key(role, lane)` |
| `crypto::nonce` implicit counter | `LaneSealer` / `LaneOpener`, plus a replay window for datagram lanes |
| 8-byte `FrameHeader` | 12-byte `FrameHeader`, with class and sequence for datagram lanes |
| `transfer::scheduler` + `assignment` (pull, ECF) | `schedule::ChunkScheduler` |
| `transfer::estimator` | `lane::LaneEstimator` and the scheduler's lane state |
| `transfer::probe` | `schedule::MarginalContributionProbe` (ported to microseconds) |
| `transfer::bitmap`, `resume` | `object::{ChunkBitmap, ResumeState}` |
| `transfer::verify` tree with a pre-pass | BLAKE3 subtree digests carried with the chunk, root at the end |
| `control` messages | `control::ControlMessage` (postcard) |
| A file-only engine | Any object, and also llts packets in six traffic classes |

These parts are different from ffsp:

1. **Traffic classes.** ffsp moves only files. CrownLink also sends input, audio and video on the
   same lanes, so each lane has an outbox with priorities, and bulk goes in small slices.
2. **No pre-pass.** ffsp hashes the whole file before it sends anything. That costs a full read
   before the first byte moves. Here each chunk is hashed when it is read for sending. The cost
   is described in section 4, finding 6.
3. **Datagram lanes.** ffsp uses only reliable streams. Here a UDP lane can carry control and
   input, with an explicit sequence and a replay window.
4. **Sans-I/O.** ffsp has its own Tokio engine. This crate has no runtime, like `llts-core`.

## 3. Research

The ranked list below comes from papers and RFCs about multipath scheduling, transport and
verified transfer.

### 3.1 Used in the crate

| # | Approach | Source | Where |
|---|---|---|---|
| 1 | Earliest-completion admission (tail guard) | ECF, Lim et al., CoNEXT 2017. BLEST, Ferlin et al., IFIP Networking 2016. | `ChunkScheduler::next_assignment` |
| 2 | Re-inject the head of the queue on a stall, duplicate the tail only near the end | XLINK, Zheng et al., SIGCOMM 2021 | `detect_stalls`, tail copies |
| 3 | Small frames and strict priority, so bulk does not block urgent frames | RFC 9218 (extensible priorities). HOL studies for HTTP/2 and QUIC. | `Outbox`, 1 ms slices |
| 4 | Shortest transfer time first for small messages, two-lane copies for input | STTF, Hurtig et al., IEEE/ACM ToN 2019. Redundant scheduling in MPTCP. | `Router` |
| 5 | Suspect state for a lane that misses a deadline | CMT-PF, Natarajan et al. (SCTP CMT) | `LaneEstimator`, `suspect` |
| 6 | Delivery-rate and min-RTT estimates | BBR delivery-rate estimation (Cheng and Cardwell, IETF ICCRG) | `LaneEstimator` |
| 7 | One radio carries bulk once, no coupled congestion control | RFC 6356 (LIA) and OLIA (Khalili et al., 2013) target fairness on a shared bottleneck. Here the bottleneck is a radio, so the crate uses a radio-group limit. | radio groups, `max_bulk_lanes` |
| 8 | BLAKE3 subtree digests that fold to the whole-file hash | BLAKE3 spec. Bao verified streaming. | `object::digest` |

### 3.2 Recommended next

| Approach | Why | Where |
|---|---|---|
| UDP GSO/GRO and `sendmmsg` on the laptop | Fewer syscalls for each Wi-Fi datagram | runtime |
| Several queued USB bulk transfers | One transfer at a time leaves the AOA link idle between transfers | runtime |
| `TCP_NOTSENT_LOWAT` on stream lanes | Keeps the socket buffer small, so priority stays in the outbox and not in the kernel | runtime |
| AES-GCM where the CPU has AES instructions, ChaCha20 otherwise | AES-GCM is faster on modern x86 and ARMv8 | `crypto` |
| No zstd on media payloads | Video, audio and images are already compressed | CrownLink features |
| Bao proofs for objects with a trusted root | Early checks for each chunk against a root that the receiver trusts | `object` |
| Per-lane congestion control in llts-core | See section 5.2 | `llts-core` |

### 3.3 Not worth it yet

- RL and learned schedulers: they add a lot of complexity, and the measured gap to ECF is
  small at two or three lanes.
- AF_XDP and `io_uring` zero-copy: the lanes are radio-limited, and the CPU is not the limit.
- A RaptorQ tail: tail copies already remove most of the tail wait.
- FastCDC deduplication: CrownLink transfers are rarely near-duplicates.

Multipath QUIC is now RFC 10069 (November 2026). Its path manager and scheduler are close to the
design here. It does not cover USB or Bluetooth, so it does not replace this layer. It is a good
reference for path validation and for the frame names.

## 4. Measured results

Release build, simulated lanes:

- USB at 280 Mbit/s with 250 µs one way
- Wi-Fi TCP at 200 Mbit/s with 2 ms one way
- Bluetooth at 1.6 Mbit/s with 15 ms one way

An input packet is sent every 8 ms during the transfer. Input p99 is its one-way delay. The figures are the same before
and after the hardening fixes.

| Lanes | Object | Time | Throughput | Share of the link sum | Input p99 |
|---|---|---|---|---|---|
| USB + Wi-Fi | 64 MiB | 1183 ms | 453.8 Mbit/s | 95 % | 1.3 ms |
| USB + Wi-Fi | 4 MiB | 81 ms | 414.8 Mbit/s | 86 % | 0.95 ms |
| USB + Wi-Fi | 300 KB | 12 ms | 200.8 Mbit/s | 42 % | 0.4 ms |
| USB | 64 MiB | 1990 ms | 269.7 Mbit/s | 96 % | 1.3 ms |
| Wi-Fi | 64 MiB | 2775 ms | 193.5 Mbit/s | 97 % | 3.05 ms |
| Bluetooth | 300 KB | 1665 ms | 1.4 Mbit/s | 90 % | 25.6 ms |

- Next to the fast lanes, Bluetooth carries almost no bulk. The tail guard gives it a chunk only
  when it can finish that chunk first. A 64 KiB chunk takes about 330 ms on Bluetooth.
- For small objects, the offer, accept and root round trips take most of the time.
- With a 2 ms slice target, input p99 on USB + Wi-Fi was 2.85 ms. The 1 ms target brought it to
  1.3 ms and cost 1 % of throughput.
- The rig delivers whole frames in order and has no loss. Section 5.1 lists what it does not
  test.

## 5. Review

The crate was reviewed two times: a self-review, and a read-only review by Codex (`gpt-6.2-sol`,
high reasoning effort). Both found the same critical defect. Codex found more problems in the
object life cycle, in storage and in the llts-core interaction.

### 5.1 Findings and status

| # | Finding | Severity | Status |
|---|---|---|---|
| 1 | A detached lane id could attach again, with the same key and the nonces at zero | Critical | **Fixed.** Retired ids are refused with `LaneRetired`. |
| 2 | A hello proves the key, but not that the peer is live on this connection. A recorded hello can claim the slot on a different connection. | High | **Open.** Needs a challenge bound to the connection, and a lane secret exported from the Noise split. Retired ids reduce the window. |
| 3 | State-changing control is sent once. It is lost with a lane or on UDP. | High | **Mostly fixed.** Control moves off a dead lane and prefers ordered lanes. The offer and the root are sent again each second. Finished objects replay their last message. Held chunks are acknowledged again. **Open:** recovery after the loss of all lanes. |
| 4 | UDP bring-up needs the hello first, and ordinary UDP errors close the lane | High | **Fixed.** Any frame that opens authenticates a datagram lane. Replays and bad frames are dropped. **Open:** the 32-bit sequence becomes ambiguous after a gap of 2^31 frames. Rekey before that. |
| 5 | "Verified" could describe bytes that never reached storage | High | **Partly fixed.** A chunk is acknowledged, put in the resume bitmap and used in the verdict only after `chunk_stored`. **Open:** a check that a resumed extent is still intact on disk. |
| 6 | No pre-pass means there is no early commitment to the content. A malicious peer can make a valid root for any bytes, and a source that changes during the transfer gives a mixed but "valid" root. | High | **Open, by design.** Without a trusted root in the offer, the root proves only that the transfer is intact, not where the content came from. Stage the bytes until the verdict. Read from a snapshot. Use a trusted root with Bao proofs when the content must be used early. |
| 7 | Object ids collide between the two directions. Messages are accepted in the wrong phase. | High | **Fixed.** Role-scoped ids: initiator odd, responder even. Wrong-phase verdicts, accepts and roots are ignored. |
| 8 | A small offer can make the receiver allocate a very large amount of memory | High | **Mostly fixed.** At most 2^22 chunks, 256 pending offers and one partial copy for each lane. **Open:** receive credit and budgets for each lane outbox. |
| 9 | llts-core sees one path. Several lanes make it reset path state, mix delays and mistake reordering for loss. | High | **Open.** See section 5.2. |
| 10 | The route size check did not count the AEAD tag | Medium | **Fixed.** Routes use `sealed_len`. **Open:** held control is not checked for size when it drains. Large resume bitmaps need paging. |
| 11 | Suspend, close and stall use different rules for which lanes can take work | Medium | **Open.** |
| 12 | The scheduler can retire an attempt that the writer still sends. A bad copy dropped good copies. | Medium | **Partly fixed.** A bad copy no longer drops the other copies. **Open:** attempt ids, and timing from wire progress. |
| 13 | `send_packet(Bulk)` was accepted but never sent | Medium | **Fixed.** It returns `BulkNeedsObject`. |
| 14 | The slice target is an estimate. The in-flight limit is for each object, not for each lane. | Medium | **Open.** |
| 15 | Copies and hashing on the session thread. The root check was quadratic. | Medium | **Partly fixed.** A missing-digest counter replaces the scan. **Open:** buffer pools and hashing on worker threads. |
| 16 | The counter was checked after sealing. Object ids could wrap. | Low | **Fixed.** |

New regression tests are in `tests/recovery.rs`:

- A retired lane is refused.
- A verdict that is still queued on a dying lane moves to another lane.
- A verdict that is lost on the wire is sent again.
- Acknowledgements that are lost with a lane are sent again.
- Both ends can offer at the same time.
- Bulk packets are refused.
- A datagram lane survives a lost hello, a replayed frame and a forged frame.

The rig does not test these yet:

- Short writes and `WouldBlock` after sealing
- UDP loss and reordering
- A failed write to storage
- A source that changes between two loads
- Real llts video and feedback over lanes with different speeds

### 5.2 llts-core and several lanes

`llts-core` has one congestion controller, one pacer and one `PathManager`, with one active
path. If the adapter gives each lane its own `PathId`, normal arrivals on USB and Wi-Fi start
path validation, and a switch resets the congestion state. If all lanes share one `PathId`, the
controller mixes delays and losses from different lanes. The pacer also stamps the departure
time before the multipath queue.

Plan:

1. First, keep paced llts traffic (video, audio and its feedback and probes) on one selected
   lane. Stripe only bulk. Input copies stay small and are not paced.
2. Share one budget where llts and bulk use the same radio.
3. Before llts uses several lanes at once, add to `llts-core`: departure and arrival times for
   each lane, feedback for each lane, pacing and a congestion budget for each lane, validation
   and clock probes on the same lane, and stream handoff that allows reordering.

## 6. Integration

### crownlink-linux

Today `features/files.rs` starts `fileshare-linux --mediums wifi send` as a child process. The
plan:

1. Give `llts-node` a lane runtime: one Tokio task for each lane, which reads into
   `receive_frame` and writes from `poll_transmit`. Write a sealed frame across readiness events,
   and set `TCP_NOTSENT_LOWAT`.
2. Get the session secret from the Noise handshake split, with a domain label for multipath.
   Do not use the long-lived link secret.
3. Send the files feature through `offer_object`. Write chunks into a staging file, call
   `chunk_stored` after each write, and publish the file only after `ObjectFinished(Verified)`.
4. Move clipboard images, message attachments and contact photos to objects.
5. Keep mirror video on one lane, as described in section 5.2.

### llts-android

1. Add the lane runtime on the JNI side: AOA through `UsbAccessory` file descriptors, RFCOMM
   through `BluetoothSocket`, and Wi-Fi through sockets.
2. Use the same `bring_up_order`: the first lane that comes up carries the invites.

## 7. Next steps

1. Connection-bound lane authentication (finding 2), with a lane secret exported from Noise.
2. Recovery after the loss of all lanes: the first new lane brings back control.
3. Budgets for each lane outbox and for receive credit (findings 8 and 14).
4. Attempt ids in the scheduler, and timing from wire progress (finding 12).
5. One rule for the lanes that can take work (finding 11).
6. A rig with loss, reordering, short writes and storage failures.
7. Buffer pools, and hashing on worker threads.
8. The lane runtime in `llts-node` and the files feature in crownlink-linux.
