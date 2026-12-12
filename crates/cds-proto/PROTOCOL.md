# cds protocol, version 1

The Mac is the server, the Android phone the client. Transport is TCP.
All integers are big-endian unless noted.

## Keys

Each device has a static X25519 key pair (the Noise static key).
Fingerprint of a public key `K`: the first 8 bytes of
`BLAKE2s-256("cds fingerprint v1" || K)` as 16 lowercase hex digits.
Public keys in text are base64url without padding (43 characters).

## Pairing URI

The Mac shows a QR code with

    cds://pair?v=1&k=<K>&s=<S>&n=<name>&a=<ip:port>[&a=<ip:port>...]

- `v`: `1`. Any other value is rejected.
- `k`: the Mac's static public key, base64url, no padding (32 bytes).
- `s`: a fresh random 16-byte secret, base64url, no padding.
- `n`: the Mac's name, percent-encoded UTF-8, 1 to 63 bytes, no control
  characters. For display only until the Mac's Hello confirms it.
- `a`: 1 to 8 addresses where the Mac listens (`1.2.3.4:5`, `[::1]:5`),
  percent-encoded, port not 0.

Scheme and host are case-insensitive; parameters may come in any order;
`v`, `k`, `s`, `n` appear exactly once; unknown parameters are ignored;
`+` decodes as a space; at most 1024 characters; no fragment.

The secret is single-use: the Mac accepts one successful pairing with
it, for 10 minutes by default, and drops it after 3 failed attempts.

## Connection start

The client opens TCP and sends a 5-byte preamble, `CDS1` followed by a
mode byte: `0x01` pairing, `0x02` reconnect. The preamble is also the
Noise prologue of the handshake that follows. Anything else makes the
server close the connection.

Handshake messages are framed as `u16 length || Noise message`. Their
payloads are empty (receivers ignore them; reserved). The whole
handshake, Hello exchange included, must finish within 10 seconds.

### Pairing: `Noise_XXpsk3_25519_ChaChaPoly_BLAKE2s`

Initiator: phone. PSK = `BLAKE2s-256("cds pair psk v1" || S)`.

    -> e
    <- e, ee, s, es
    -> s, se, psk

After message 2 the phone aborts unless the Mac's static key equals
`k` from the URI. The Mac only answers while a pairing offer is open and
learns whether the phone knows `S` when message 3 decrypts. On success
each side stores the other's static key (and the name from its Hello).

### Reconnect: `Noise_IK_25519_ChaChaPoly_BLAKE2s`

Initiator: phone, which knows the Mac's static key.

    -> e, es, s, ss
    <- e, ee, se

The Mac decrypts the phone's static key from message 1 and checks it
against its paired list. If the key is unknown or message 1 does not
decrypt, it closes the connection without sending anything. (KK is not
used: its first message cannot be processed without already knowing the
phone's key, so a Mac with several paired phones would have to try each.)

## Transport

After the handshake each direction is a sequence of frames,
`u16 length || Noise transport message` (at most 65535 bytes, so at
most 65519 bytes of plaintext). Nonces count from 0 in each direction.

The plaintext carries messages. A message starts at a frame boundary;
its first frame's plaintext is

    u32 L || u16 kind || body...

where `L` = 2 + body length, 2 to 32 MiB. If the body does not fit,
the following frames carry the rest of it, nothing else. Frames of two
messages never interleave. A short first frame, a bad `L`, a frame
running past the message end or a failed decryption ends the
connection.

The first message in each direction is Hello. Each side sends Ping
every 30 seconds and answers Ping with Pong (both may be skipped while
it is busy sending, since any frame counts); a peer from which no frame
arrived for 90 seconds is dead.

## Messages

A receiver skips messages of kinds it does not know.

| Kinds | Area |
| --- | --- |
| `0x0000`-`0x00FF` | session |
| `0x0100`-`0x01FF` | clipboard |
| `0x0200`-`0x02FF` | AirPods (reserved) |
| `0x0300`-`0x03FF` | Handoff (reserved) |
| `0x0400`-`0x04FF` | camera and mic (reserved) |
| `0xF000`-`0xFFFF` | experiments, never in a release |

| Kind | Name | Body |
| --- | --- | --- |
| `0x0001` | Hello | name: str, platform: u8 (1 Mac, 2 Android), version: str, caps: list of str |
| `0x0002` | Ping | empty |
| `0x0003` | Pong | empty |
| `0x0101` | Clip | id: varint (random per copy), type: u8, then for type 1 (text) text: str; for type 2 (image) mime: str, data: bytes (at most 16 MiB). Other types: ignore the clip. |

Body encoding: fields in order; `u8` is one byte; `varint` is unsigned
LEB128 (at most 10 bytes, fits u64); `str` is `varint length || UTF-8`;
`list` is `varint count || items`; `bytes` is `varint length || bytes`. A decoder ignores bytes after the
fields it knows and reads absent trailing fields as 0 or empty, so new
fields are only ever appended.

### Clipboard

A side that lists `clipboard` in its Hello caps sends and takes Clip; a
side sends Clip only to peers that list it. On a copy the sender picks a
new random id. The Mac writes a phone's clip to its clipboard (Universal
Clipboard then takes it to the iPhone) and forwards it, body unchanged, to
the other phones that list `clipboard`, never back to the sender. Each
side remembers the ids it sent or wrote lately and neither sends a clip it
wrote back nor takes one it already has. Images the Mac sends are
`image/png` (or `image/jpeg` if that is all it has); the Mac takes PNG,
JPEG, GIF, WebP and HEIC. Copies marked secret (password managers) and text
over 1 MiB are not sent.

## Discovery

The Mac advertises `_cds._tcp.local.` with its name as the instance
name and TXT `id=<fingerprint>`. The phone browses and connects to the
instance whose `id` matches the paired Mac; the handshake, not the
fingerprint, authenticates it.
