# ProtoEmb wire format

This is the on-wire contract a ProtoEmb protocol speaks. It has two layers: the
**frame** (transport framing + integrity) and the **payload** (struct
encoding). The frame layer is implemented twice today — in the Rust
`protoemb-framing` crate (host) and in the generated C runtime (device) — and
both must agree with this document.

## 1. Frame layer

All multi-byte frame fields are little-endian. Every frame begins with a sync
byte `0x55`.

```text
READ request:   [0x55] [0x00] [CMD]
WRITE request:  [0x55] [0x01] [CMD] [LEN_LO] [LEN_HI] [DATA…] [CRC8]
NACK response:  [0x55] [0x00] [CMD] [REASON]
ACK response:   [0x55] [0x01] [CMD]
DATA response:  [0x55] [0x02] [CMD] [LEN_LO] [LEN_HI] [DATA…] [CRC8]
NOTIFICATION:   [0x55] [0x03] [0x00] [LEN_LO] [LEN_HI] [DATA…] [CRC8]
```

- **Type byte** is direction-overloaded: `0x00` = READ (host→device) or NACK
  (device→host); `0x01` = WRITE or ACK; `0x02` = DATA; `0x03` = NOTIFICATION.
- **REASON** says why the device refused the request. Codes below `0x20`
  belong to the runtime and are the same for every protocol; a schema adds
  its own from `0x20` up under `nack_reasons` (see below).
- **LEN** is a 16-bit payload length; payloads are capped at `MAX_PAYLOAD`
  (default 4096).
- **CRC8** is CRC-8/MAXIM (poly `0x8C`, reflected) over `DATA` only.
- The streaming parser resynchronises by scanning for `0x55`; there is no
  byte-stuffing, so integrity rests on the CRC plus a clean stream.
- The link is stop-and-wait, so a request that times out ends its exchange.
  The host client then drops any frame it is part-way through (a reply that
  lost bytes on the wire), and the next reply is parsed from its sync byte: a
  short or lost reply costs one response timeout.

### NACK reasons

| Code | Name | Sent when |
|---|---|---|
| `0x00` | `REFUSED` | a handler returned plain `NACK` |
| `0x01` | `UNKNOWN_COMMAND` | no handler exists for the command |
| `0x02` | `BAD_CRC` | the WRITE frame's payload failed its CRC |
| `0x03` | `BAD_SIZE` | the payload is not the size the command takes |
| `0x04` | `UNAVAILABLE` | a read provider returned false |
| `0x05` | `BAD_VALUE` | a typed write's payload names an enum variant the schema does not define (its handler is not called) |
| `0x20`– | schema | a handler returned `NACK_<NAME>` |

A schema declares its reasons in order; each is numbered from `0x20` unless it
gives a `value`:

```yaml
nack_reasons:
  - { name: SD_NOT_OPEN, description: "No program file is open on the SD card." }
  - { name: BUSY, value: 0x30, description: "A test is already running." }
```

C handlers return `<PREFIX>_RUNTIME_WRITE_DISPOSITION_NACK_<NAME>` (or the
`QUERY` form), and the runtime sends that reason's code. TypeScript gets
`NACK_REASON` and `NACK_REASON_INFO`; Rust gets `NACK_REASONS`.

`command` (`CMD`) selects a message. READ and WRITE command-id spaces are
independent; a DATA frame's command identifies which response payload it
carries (the generator enforces that DATA-producing command ids are unique).

### Source-addressed frames (framing crate only)

For a shared bus, `protoemb-framing` can build and parse request frames that
carry a 1-byte source node id after the sync byte:

```text
READ request:   [0x55] [SRC] [0x00] [CMD]
WRITE request:  [0x55] [SRC] [0x01] [CMD] [LEN_LO] [LEN_HI] [DATA…] [CRC8]
```

`build_read_frame_from` / `build_write_frame_from` build them, and
`FrameParser::with_addressing()` expects the same `[SRC]` byte after the sync
byte of every response frame it parses (`source()` returns it). The CRC still covers `DATA` only. Nothing else
speaks this layout: the generated C runtime, the runtime `Client` and the
TypeScript target use the unaddressed frames above, so an addressed link needs
its own device-side framing.

## 2. Payload layer (struct encoding)

A struct is either `packed` (bit-level, no padding) or `aligned` (byte-level,
fixed C-type sizes). Both produce a **fixed wire size** known at generation
time (`*_WIRE_SIZE`). Fields are laid out in declaration order.

### Scalars

- **Integers** (`int8`/`uint8`, `int16`/`uint16`, `int32`/`uint32`) use the
  field's declared width (aligned) or a bit count derived from
  `min`/`max`×`scale`, or an explicit `bits:` (packed). There are no 64-bit
  integers; the generator rejects `int64`/`uint64` and any unknown type name.
- **`scale`** maps physical units to integer wire steps.
- **`min`** shifts to offset-binary so the full bit range is usable for signed
  or non-zero-based ranges. Wire offset uses `min_wire = min * scale` when
  combined with scale.
- A fractional `scale` is only valid on a `float` field. `float` is supported
  in packed structs and unions only; the generator rejects it in aligned ones.
- A packed offset-binary or unsigned field holds codes `0` to `2^bits - 1`. Every
  encoder holds a value outside that range to it: a value below the field's
  `min` packs as code `0`, and one above the top packs as the highest code (for
  a scaled integer field held in whole units, the highest whole unit), so a
  reader sees the end of the range the value passed. A signed field without a
  `min` packs two's complement.

#### Memory models (scale / `raw_storage`)

| Encoding | `raw_storage` | C | Rust | TypeScript |
|---|---|---|---|---|
| packed | false | physical; wire = `(v - min) * scale` | same | same |
| packed | **true** | **raw** scaled int (mN/µm); wire = `v - min_wire` | **same as C** | **physical API (A2)**; wire = `(v - min) * scale` (matches C when `v_phys = raw/scale`) |
| aligned | false | physical; wire applies `* scale` on LE store | same | same |
| aligned | true | raw LE copy of scaled int | same | still applies `* scale` today (physical) — use raw ints carefully |

`raw_storage: true` also generates C `set*/get*` accessors that convert physical
↔ raw. Host TypeScript keeps physical units for ergonomics (product choice A2);
firmware C and host Rust SIL use raw scaled integers so they share one memory
model with the device.

### Enums

A plain enum is encoded as its variant **index** in `ceil(log2(count))` bits. A
`remap: true` enum has sparse semantic **values**; the wire still carries the
compact index, with generated index↔value tables (a dense array, or a sorted
table + binary search when the value span is large and sparse).

An enum whose variant count is not a power of two leaves indices that name no
variant (eleven variants in four bits leave 11–15), and a newer schema may
append variants an older reader does not know. A C decoder returns false for a
payload that names no variant it knows, and the runtime refuses such a typed
write with `BAD_VALUE` rather than act on a command it cannot read. The host
codecs (TypeScript, Rust) still decode such a payload, so a host can show a
device's newer state.

### Composite types

- **Nested struct** (`type: OtherStruct`): the child's layout is inlined at the
  parent's offset. Parent and child must share an encoding.
- **Array** (`count: N`): `N` consecutive elements of the field type. Wire size
  = `N × element_size`. Elements may be scalars, enums, bools, or nested
  structs.
- **Optional** (`optional: true`): a 1-bit (packed) / 1-byte (aligned) presence
  flag precedes the always-allocated value. If the flag is clear the value is
  ignored on decode (`None` / `null` / `*_present == false`). Cannot combine
  with `count` or `string`.
- **Tagged union** (a top-level `unions:` type used as a field): a discriminant
  tag (`ceil(log2(N))` bits packed / 1 byte aligned) followed by a payload
  region sized to the **largest** variant, so the wire size stays fixed. Decode
  reads the tag and interprets the payload as that variant. Emitted as a C
  tagged struct, a Rust enum, and a TS discriminated union (`{ tag, value }`).
  Variants are scalars/enums/bools (struct variants are future work).

### Strings

A `string` is a fixed `max_length`-byte field, NUL-padded, decoded up to the
first NUL.

## 3. Versioning

`protocol_version` is emitted as a constant in every target. It is **not**
currently part of the frame; a version handshake / frame field is future work.
