# Blob storage

The BlobStore keeps archive bytes unchanged under content addresses that this service owns, and names them with fleet blob references. The rules that every repository shares are in `docs/specs/blob-references.md` of `ratatoskr-workspace`.

## Storing

- `store` hashes the stream with SHA-256 while the bytes arrive. It returns a `BlobRef` with the owner `ratatoskr-chatgpt`, the digest and its algorithm, the media type that the caller declared, and the byte length.
- The same bytes always give the same digest and length, and only one object exists for them. A second store does not rewrite the object.
- Bytes go to a staging file first and are published in one atomic step, so a partial write never appears under a final address. After an interrupted write, a later store of the same bytes succeeds.
- A published object is never modified or replaced. Only an erasure removes it.
- An invalid media type or a failed stream publishes nothing.

## Reading

- Verification checks the owner, the algorithm, the length, and the digest of the bytes on disk. A foreign owner, a difference or an absent object is reported as missing, and never as different content.
- The media type is not stored beside the object, so it is not compared.
- Resolving a reference without verification checks only the owner. A foreign reference is refused before any object is read.
- Any other failure to read, such as a directory that refuses reads, is reported as an unavailable store. The caller can try again and concludes nothing about the object.

## Erasing

- Erasure takes one exact `BlobRef` and is idempotent: an absent object is a success.
- It refuses a foreign owner, an unsupported algorithm, a malformed address, a wrong length, a target that is not a regular file, a target outside the object root, and bytes that do not match the digest. A refusal deletes nothing.
- The store does not know who uses an object. [Privacy deletion](privacy-deletion.md) checks in the database that no retained record points at the same address, and records a shared object as `retain_shared` instead of erasing it. A retained reference of another account stays valid.

## Backend

What storing means (digest, reference, immutability) is separate from where the bytes are. The file-system backend sits behind an internal interface, so a remote object store can replace it without a change to callers or references. No caller may depend on the directory layout.

Tests: `crates/chatgpt-archive/tests/blob_store.rs`.
