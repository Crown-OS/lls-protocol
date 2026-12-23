# llts-multipath

`llts-multipath` is the multi-medium transport for CrownLink. One session with a peer uses
several lanes at the same time:

- Wi-Fi, over TCP or UDP
- USB, over Android Open Accessory
- Bluetooth, over RFCOMM or L2CAP

CrownLink uses this layer for file transfers between connected peers that allow Files.
The control session starts on LLTS over UDP. File bytes use authenticated ordered streams.
The packet API also supports datagrams. The current applications keep mirror traffic on the
original LLTS media path.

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
| `crypto` | `SessionSecret` derives one key for each lane and direction with BLAKE3 `derive_key`. An ordered lane uses an implicit nonce counter. A datagram lane sends a 32-bit sequence, extends it to 64 bits and checks it in a replay window. The join proof binds both challenges to the session. See section 1.1. |
| `route` | Gives each llts packet a lane, or two lanes. Its class sets the rule. See section 1.2. |
| `lane` | `Outbox` keeps one queue for each class. `LaneEstimator` keeps the RTT, the delivery rate and the suspect state. |
| `object` | The chunk layout, bitmap, offer, resume state and BLAKE3 subtree digests. |
| `schedule` | `ChunkScheduler` and the marginal-contribution probe. See section 1.3. |
| `control` | Lane invite, request and close, ping and pong, and the object life cycle (offer, accept, decline, cancel, ack, root and done). |
| `session` | `MultipathSession` combines all the modules into one state machine. |

### 1.1 Lanes

The driver exports one multipath session from the Noise split. Both peers retain the
initiator and responder roles of the control session. Each new stream uses a fresh lane id.
The initiator can allocate an id even when no other lane survives.

Each peer sends a 32-byte challenge. It contains the session tag, lane id, protocol version,
role, medium, delivery mode, maximum frame length and 16 random bytes. Both ends use the smaller frame limit. Each peer proves the two challenges in
initiator order with its directional key. The responder commits a slot only after it verifies
the proof. Both ends derive traffic keys for this exchange. The first sealed frame is a hello.
A datagram lane can also start with another authenticated frame if the hello was lost.

When a lane goes down, the session retires its id. Other lanes take its chunks and queued
control messages. Offers, roots and pending cancellations retry when a new lane joins.
After 1.5 seconds without UDP, a peer requests backup on its authenticated ordered lanes.
Each side copies sealed control packets to the lanes while UDP is silent or the other side
has a current request. A one-byte heartbeat carries a request or an acknowledgement.
An acknowledgement keeps the session alive without renewing the request. Requests expire
after 1.5 seconds. UDP probes and feedback stay on UDP so lane traffic does not change
path validation, RTT or clock estimates. Both copies of a control packet use the same replay
check. The outage tests drop one or both directions of UDP for seven seconds and send a
state update and a file over a Unix stream that stands in for USB. After UDP recovers, the
tests disconnect the stream and check another update.

The session keeps the transfer state in memory while the parent LLTS connection is alive.
Stopping that connection ends the transfer. On access revocation, the runtime removes
staged data, queues and lane keys. It retains the retired ids.

### 1.2 Traffic classes

| Class | Route | Outbox |
|---|---|---|
| Control | The lane that delivers first, counting its queue (STTF). Ordered lanes go first. | Strict priority. |
| Input | STTF. A copy also goes on a second lane when the best lane is a datagram lane or is suspect. | Strict priority. The oldest frames are dropped. |
| Audio | Pinned to one lane, with hysteresis: a 300 ms dwell and a margin of 25 % + 1 ms. Lanes slower than 1.25 times the class rate are not used. | Strict priority. The oldest frames are dropped. |
| Video | Pinned, the same as audio. | After audio. Data and bulk get a turn after each 128 KiB of video. The oldest frames are dropped. |
| Data | STTF. | Reliable. |
| Bulk | The chunk scheduler, never `send_packet`. | The scheduler checks urgent traffic between sealed slices. It targets 1 ms per slice. On slow links, even the usual minimum of 2 KiB can take longer. The maximum is 64 KiB. |

### 1.3 Objects

- The sender offers an object (length, opaque metadata of up to 4 KiB and an optional root).
  The application on the other end accepts it, can give resume state, or declines it.
- The chunk length is a power of two from 64 KiB to 1 MiB, and is about 1/64 of the object.
- The core can stream without a pre-pass. The file service hashes a private snapshot first. The first slice of each chunk carries the chunk's BLAKE3
  subtree digest. When all chunks have been read, the sender sends `ObjectRoot`. The receiver
  folds its digests and compares the result with the sender root and with the offer root, if the
  offer has one.
- Each send of a chunk on a lane is an attempt with its own `AttemptId`. The slice header carries
  it, and the acknowledgement gives it back, so a late acknowledgement cannot time a newer send.
  The writer stops an attempt that the scheduler has retired.
- The default receiver writes a verified chunk through `Output::StoreChunk` and acknowledges it at once as
  landed. The sender uses that acknowledgement for timing and never sends the chunk again. The
  chunk goes into the resume bitmap and the verdict only after `chunk_stored`.
  The file service uses `accept_for_publication`. Its disk worker handles `VerifyAndStore` and reports each chunk only after verification and a successful write. The sender still gets the landed acknowledgement at once: a copy that fails on the disk worker ends the object with `chunk_store_failed`. A verified root triggers `PublishObject`.
  The peer gets success only after `object_published` reports a successful file sync and publication.
  Android then copies the verified file from private storage to Downloads.
- Receive credit: the receiver gives a window in chunks (`Tuning::receive_window_bytes`). Each
  acknowledgement tells the sender how many chunks are not stored yet. The sender keeps
  outstanding plus unstored chunks inside the window, so a slow disk slows the sender. The
  receiver drops a new chunk that would go past the window.
- A failed write (`chunk_store_failed`) or read (`chunk_load_failed`) ends the object on both ends.
  A load that the session did not ask for, or no longer needs, is ignored. After four copies that
  fail their digest, the receiver ends the object as `Corrupt`. With publication, the disk worker
  checks the digest, and the first bad copy ends the object as `StorageFailed`.
- Each acknowledgement has a sequence number, so an old storage count that crosses a newer one on
  another lane is ignored. A receiving object that gets no slice for one second sends its credit
  again, so a lost credit cannot stop a sender at the end of its window.
- A slice, acknowledgement or root for an object that the other end no longer knows (for example
  after `revoke`) is answered with a cancel, so neither end waits for ever.
- Resume state holds a bitmap and the digests. Before the receiver announces a held chunk, it
  reads the chunk back (`Output::ReadStoredChunk`) and checks the digest. A chunk that changed
  on disk is sent again. The held bitmap goes in pages of 2 KiB (`ObjectHeld`). The sender loads
  the held chunks again to make the root. If the root differs from the offer root, the sender
  stops with `SourceChanged`.
- The receiver allocates the bitmap and the digests only when it accepts an offer.

The scheduler pulls work: a lane asks for a chunk when it has room. The rules are:

- **ECF tail guard.** A slow lane takes a chunk only if it would finish that chunk before a faster
  lane could finish it after the work already on that faster lane.
- **In-flight limit.** The limit is proportional to the lane's bandwidth, with a window of
  150 ms + RTT. It is at least 2 chunks once the lane has a measurement. The bytes of all objects
  on the lane count against it, in bytes and not in chunks, and each object can always keep one
  chunk on a lane. A large object therefore cannot shut out a small one. The writer sends the
  loaded chunk of the object with the fewest bytes left first.
- **Delivery rate.** Samples count the bytes delivered on the lane between two acknowledgements
  (BBR style), so batched acknowledgements do not inflate the estimate. Objects on the same lane
  share one estimate.
- **Timing from wire progress.** A chunk's deadline starts when its first slice goes to the
  writer, not when the scheduler assigns it.
- **Stall detection.** A late chunk caps the lane's estimate. The chunk goes to the front of the
  queue (XLINK), and the lane becomes suspect (CMT-PF). An attempt that did not start is taken
  back and does not count against the lane. One that started stays and can still land, and the
  chunk does not go back to that lane while it is overdue there.
- **One rule for work.** A lane takes work only when it carries bulk, is not closing, suspect,
  suspended or parked. Suspend gives back the attempts that did not start.
- **Tail copies.** At the end of an object, an idle, faster lane gets a copy of a late chunk.
- **Probe.** The marginal-contribution probe stops a lane for a short time to measure if it
  helps. If it does not help, the probe parks the lane. When no other lane can work, the
  stopped lanes come back and the probe starts again.
- **Radio groups.** Only one lane of each radio carries bulk: Wi-Fi and Wi-Fi Direct share one
  radio, and Bluetooth and 2.4 GHz Wi-Fi share another. `max_bulk_lanes` limits the number of
  bulk lanes.
- **Object order.** When there are several objects, the object with the fewest bytes left goes
  first.

### 1.4 Session API

`MultipathSession` uses a pull model:

- **Input:** `receive_frame`, `handle_timeout`, `send_packet`, `offer_object`, `accept_object`,
  `accept_for_publication`, `decline_object`, `cancel_object`, `chunk_loaded`,
  `chunk_loaded_hashed`, `chunk_load_failed`, `chunk_stored`, `chunk_store_failed`,
  `stored_chunk_read`, `stored_chunk_missing`, `recycle_buffer` and `object_published`.
- **Output:** `poll_transmit(lane)` gives the next sealed frame for a lane. `poll_output` gives
  events: `LaneHasData`, `LaneAuthenticated`, `LaneInvited`, `LaneRequested`,
  `PeerClosingLane`, `Packet`, `ObjectOffered`, `LoadChunk`, `StoreChunk`, `VerifyAndStore`,
  `ReadStoredChunk`, `PublishObject`, `ObjectProgress` and `ObjectFinished`.
  `next_timeout` gives the time of the next timer. `ObjectFinished` comes once for each object,
  except after the application cancels or declines it.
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

The original review covered the transport and the object life cycle. Follow-up reviews
included the platform adapters, worker queues, storage and path handling.

### 5.1 Findings and status

| # | Finding | Severity | Status |
|---|---|---|---|
| 1 | A detached lane id could attach again, with the same key and the nonces at zero | Critical | **Fixed.** Retired ids are refused with `LaneRetired`. |
| 2 | A hello proves the key, but not that the peer is live on this connection. A recorded hello can claim the slot on a different connection. | High | The connection challenge and export are in section 1.1. The replay test uses a recorded proof. |
| 3 | State-changing control is sent once. It is lost with a lane or on UDP. | High | Control moves off a dead lane and prefers ordered lanes. The offer and the root are sent again each second. Finished objects replay their last message. Held chunks are acknowledged again. When the first lane comes back after the loss of all lanes, offers and roots are sent again at once. Cancellation retries until acknowledged. The session retains up to 256 pending cancellations. |
| 4 | UDP bring-up needs the hello first, and ordinary UDP errors close the lane | High | **Fixed.** Any frame that opens authenticates a datagram lane. Replays and bad frames are dropped. The sender stops a datagram lane at 2^31 frames. Connect a fresh lane to continue. |
| 5 | "Verified" could describe bytes that never reached storage | High | **Fixed.** A chunk goes in the resume bitmap and the verdict only after `chunk_stored`. A failed write ends the object. Resumed chunks are read back and checked before they are announced. |
| 6 | No pre-pass means there is no early commitment to the content. A malicious peer can make a valid root for any bytes, and a source that changes during the transfer gives a mixed but "valid" root. | High | **Partly fixed.** If the offer has a root and the source no longer matches it, the sender stops with `SourceChanged`. Loads are limited and checked for length, and stale loads are ignored. **Open, by design:** without a trusted root in the offer, the root proves only that the transfer is intact. The runtime stages the bytes until the verdict and reads from a snapshot. |
| 7 | Object ids collide between the two directions. Messages are accepted in the wrong phase. | High | **Fixed.** Role-scoped ids: initiator odd, responder even. Wrong-phase verdicts, accepts and roots are ignored. |
| 8 | A small offer can make the receiver allocate a very large amount of memory | High | **Mostly fixed.** At most 2^22 chunks, 256 pending offers and one partial copy for each lane. An offer allocates no bitmap or digests until it is accepted. Receive credit limits the chunks that wait for storage. The file runtime caps each peer at eight files per direction and each incoming file at 262144 chunks. It reserves space before acceptance. |
| 9 | llts-core sees one path. Several lanes make it reset path state, mix delays and mistake reordering for loss. | High | Independent path state is available in llts-core. See section 5.2. |
| 10 | The route size check did not count the AEAD tag | Medium | **Fixed.** Routes use `sealed_len`. Held control is checked for size. Resume bitmaps go in 2 KiB pages, and empty pages are not sent. |
| 11 | Suspend, close and stall use different rules for which lanes can take work | Medium | **Fixed.** One sync from the lane slots, and one `takes_work` rule in the scheduler. |
| 12 | The scheduler can retire an attempt that the writer still sends. A bad copy dropped good copies. | Medium | **Fixed.** Attempt ids on the wire and in acknowledgements. The writer stops a retired attempt. Deadlines start at the first slice. |
| 13 | `send_packet(Bulk)` was accepted but never sent | Medium | **Fixed.** It returns `BulkNeedsObject`. |
| 14 | The slice target is an estimate. The in-flight limit is for each object, not for each lane. | Medium | **Mostly fixed.** The in-flight limit counts all objects on a lane, and objects share the lane estimate. The 1 ms target does not bound delays from changes in link speed or blocked writes. Measure input delay during bulk transfers on each medium. |
| 15 | Copies and hashing on the session thread. The root check was quadratic. | Medium | A missing-digest counter replaces the scan. Chunks load as `Arc<[u8]>` with no copy, the runtime can give the digest (`chunk_loaded_hashed`), and stored buffers come back through `recycle_buffer`. The file service verifies incoming chunks on its disk worker. |
| 16 | The counter was checked after sealing. Object ids could wrap. | Low | **Fixed.** |

New regression tests are in `tests/recovery.rs`:

- A retired lane is refused.
- A verdict that is still queued on a dying lane moves to another lane.
- A verdict that is lost on the wire is sent again.
- Acknowledgements that are lost with a lane are sent again.
- Both ends can offer at the same time.
- Bulk packets are refused.
- A datagram lane survives a lost hello, a replayed frame and a forged frame.

`tests/objects.rs` covers the object life cycle: the receive window with a slow disk, failed
writes and reads, a source that differs from its offer root, stale loads, an empty object,
several objects on one lane, a credit lost with the last lane, a verdict that comes before the
sender heard the accept, and an object that the receiver forgot.

The stream tests in `llts-node` use short reads, short writes, `WouldBlock`, TCP and Unix
sockets. One test removes the second stream during a 16 MiB transfer and checks both the
received bytes and the existing file with the same name. The Android Rust tests pair two
host runtimes, send files in both directions and revoke and restore file access.

### 5.2 Media

`PeerSession` defaults to one path. With `set_max_paths`, it tracks validation, feedback,
loss, pacing and congestion for each path. Use `assign_stream` to move a stream between
validated paths. The handoff delays early arrivals from the faster path. Use `path_metrics`
to inspect the queue and delivery rate.

Mirror video, audio and feedback stay on the primary LLTS transport in the applications.
The file worker leaves Wi-Fi bulk traffic uncapped while the media path is clear.
During congestion it halves the measured file rate, then halves the limit every 100 ms
to a floor of 1024 kbit/s. It raises the limit in steps when the queue clears. Control
and input can still leave before the next bulk deadline. USB has a separate budget.
Android uses the single bulk lane policy if system power saving is on at runtime start.
Measure playback and transfer rates together on the target hardware before enabling a
different routing policy.

## 6. Integration

The LLTS file listener uses TCP on the same numeric port as LLTS UDP. Permit both
protocols on the test network. The initiator dials the responder. The worker accepts
additional USB and Bluetooth streams. Each writer retains partial ciphertext until
the socket accepts it. The Linux and Android send paths use FFSP when an authenticated
lane is unavailable. Linux publishes files to `$XDG_DOWNLOAD_DIR/CrownLink` or `~/Downloads/CrownLink`.
The IPC service keeps the last 128 transfer updates by transfer id. Use
`cancel_file(id, transfer)` to cancel an incoming or outgoing LLTS transfer. On Android,
select Cancel in the Files or Send card. Local transfer ids distinguish concurrent sends
of the same file. Android saves verified
files under `filesDir/llts/received` and copies them to `Download/CrownLink`. The service
retries unpublished files on startup. Neither receiver replaces an existing file.

The device announces a change to Files access over the paired control session. Both ends
stop pending transfers. The receiver keeps cancellation replies so an old offer cannot
restart a transfer after access returns. A separate worker syncs verified bytes before
publication. A cancellation before the final rename claim prevents publication. A worker
that has claimed the rename reports its result even if access changes.

The receiver reserves space before it accepts an offer. It leaves 256 MiB free.
If the file system cannot preallocate blocks, workers in the same process count pending
files against the free space until they close. Each incoming transfer locks its staging
file. When a peer worker starts, it can remove unlocked `.llts-<16 hex digits>.part`
files older than one hour. It only removes private, single-link regular files owned by
the current user. A process restart ends active transfers. Start the transfer again.

On Linux, start the daemon with the selected environment variables. The native bridges
require exactly one connected phone or tablet that allows Files.

- Set `CROWNLINK_USB=1` to enable Android Open Accessory. This can switch the phone's USB
  mode. Accept the accessory prompt on the phone.
- Set `CROWNLINK_BLUETOOTH` to the bonded phone's Bluetooth address for RFCOMM.
  Grant the Android app permission to connect to nearby devices.
- To use LE L2CAP, set `CROWNLINK_L2CAP=1`. The computer gets the address from the
  latest linked BLE beacon for the paired phone. BlueZ supplies the address type.
  This mode ignores the Classic Bluetooth address. Permit Nearby devices on the phone. The phone advertises a connectable beacon while the listener is open. The
  listener sends its dynamic PSM over an authenticated file lane every two seconds.
  Open Wi-Fi or USB first. The computer discards the PSM after eight seconds without
  an update. LLTS authenticates and encrypts the new channel before use.

For phone testing, build both apps from the same checkout. Run `just android-symbols`
with the Android NDK configured. Include the FFSP JNI library for the fallback.
Check the lane reports, compare hashes in both directions, remove and reconnect one
medium at a time, and confirm that access revocation stops an active transfer.
Tests on simulated lanes and loopback sockets do not measure hardware throughput.

### 6.1 Phone test sequence

1. Install matching builds. Pair on Wi-Fi and enable Files on both devices. Keep USB
   accessory mode off for the first run. Use a disposable test file with a known
   SHA-256 digest. Record its size and hash before sending.
2. Send the file in each direction. Check the downloaded copy, its size and its digest.
   Send it again with the same name. Both copies must exist. Check for a Wi-Fi lane
   in the reports. An FFSP transfer does not count as an LLTS test.
3. Enable one additional medium. Use a USB data cable for AOA. Run RFCOMM and LE
   L2CAP in separate tests. On Linux, set `CROWNLINK_LOG=info,crownlink_linux::peer=debug`.
   Android writes lane reports to the `llts` log tag. Check for the medium in a report
   after authentication. Compare the per-lane byte counts before and after the send.
4. During a large transfer, remove the fastest link. Confirm that the transfer finishes
   without another offer. Repeat with Wi-Fi off for at least seven seconds while USB
   stays up. Restore Wi-Fi and remove USB. Check a new transfer and a device state update.
5. Cancel a send. Cancel a receive. Then disable Files during a transfer. Check that
   both sides stop and no partial file appears in Downloads. Enable Files again and
   repeat the same transfer. Expect one complete file.
6. Run a mirror and a file transfer together. Compare visible playback, input delay,
   dropped frames and file throughput with the single-medium run. Record the phone model,
   Android version, power saving mode and each active medium with the measurements.

### 6.2 Phone test results, 2026-12-21

A POCO X6 5G with Android 16 and a Linux laptop ran matching LLTS builds.
The test app used a separate package and the desktop daemon used a private store.
The phone accepted the desktop QR invitation through the test harness.
The tests compared SHA-256 digests of the source and the published copy.

| Test | Observed result |
| --- | --- |
| Wi-Fi | The 8 MiB download and 2 MiB upload matched. |
| Wi-Fi and Android Open Accessory | The 32 MiB download and 8 MiB upload matched. |
| Loss of Wi-Fi | The phone disabled Wi-Fi for 10 seconds during a 96 MiB download. The transfer continued over USB with the same transfer ID. The digest matched. Wi-Fi joined again. |
| LE L2CAP | A test daemon removed the TCP file lane after LE authentication. A 1 MiB download and a 256 KiB upload completed over LE alone with matching digests. |
| Wi-Fi, USB and LE L2CAP | All three byte counts increased during a 32 MiB download with a nested desktop mirror. The digest matched. Android reported rendered frames. |
| Wi-Fi and bonded RFCOMM | Both lanes carried data in both directions. The 8 MiB download and 2 MiB upload matched. |
| Wi-Fi, USB and bonded RFCOMM | The phone received 32 MiB and sent 8 MiB concurrently. All three byte counts increased in both directions. Both digests matched. |
| Cancellation and file access | Cancelling on the receiver and disabling Files during a separate transfer removed the staging files. A repeated name produced a separate complete copy. |

Before the LE change, the channel stalled after about 32 KiB in a download.
The desktop now limits each LE service data unit to 240 bytes in both directions.
A Bluetooth connection can need several retries after the phone restarts its listener.
The regular desktop capture returned `RenderFailed` once. The nested compositor test
used the AMD GPU. It does not verify capture on the regular desktop.
These tests did not measure sustained throughput or exercise a physical cable pull.
