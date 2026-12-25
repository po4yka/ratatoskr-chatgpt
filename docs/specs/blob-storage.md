# Blob storage

The BlobStore keeps archive bytes unchanged under content addresses that this service owns, and names them with fleet blob references. The rules that every repository shares are in `docs/specs/blob-references.md` of `ratatoskr-workspace`.

## Storing

- `store` hashes the stream with SHA-256 while the bytes arrive. It returns a `BlobRef` with the owner `ratatoskr-chatgpt`, the digest and its algorithm, the media type that the caller declared, and the byte length.
- The same bytes always give the same digest and length, and only one object exists for them. A second store does not rewrite the object, and gives its file a new time.
- Bytes go to a staging file first and are published in one atomic step, so a partial write never appears under a final address. The staging file goes at the end of the write, whatever its result. After an interrupted write, a later store of the same bytes succeeds.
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

## Blobs that no row names

A process can end between the commit or the rollback of its work and the erasure of the bytes that the work left, and an erasure can fail. A deletion does not find such a blob, because no row names it. So a service with a database looks through its store at every start and then every 24 hours.

| File | Erased when |
|---|---|
| A blob that no row names | It was not written for 1 day |
| A raw archive that no row names, which is any blob that begins like a ZIP | 31 days after a pass of this database saw it first |
| A staging file of the store | It was not written for 1 day |
| A file in the staging folder of the [receipt](archive-receipt.md) | It was not written for 1 day, and no run in `received` or `hashed` has its id |
| A blob from before the database was created | Never |
| A file or a folder with a name that this store does not write | Never |

- The month is the retention of a raw archive without a row. It is for a restore: after a backup is restored, the database does not know the archives that came after the backup, and nothing can make them again. Everything else can be read from its archive again. An operator who restores a backup has at least 30 days to copy the files or to send the archives again, however old the backup is.
- `chatgpt_archive.database_origin` holds when the last complete pass began, and a restored database holds the time from its backup. A raw archive without a row that was written later is new to the database: the pass sets its file time to its own start. All others go by the file time. When a pass stops early, finds no folder of objects, or cannot read or renew such a file, the time stays as it was, and the next pass renews them again.
- A pass looks at no file of the last day. So a raw archive that came within a day before a pass can count from its file time, which is why the limit has one day more than the month.
- The same row holds the time when the database was created. A new database over an old store erases nothing of it.
- The pass reads the names of one folder at a time and looks up 100 blobs at once, without a lock. Those that no row names go through the [erasure protocol](privacy-deletion.md#blob-lock), 100 in one transaction at most. It takes the erasure gate alone and the lock of each digest, and then looks at the rows and at the age again. So it waits for a running import, whatever the age of its blobs.
- One check decides whether a row names a blob, for the pass, a deletion and an import. It reads every column of the schema that names one, the evidence of a deletion included. Only the items of a deletion do not count, because they name what it erases.
- A damaged blob is not erased and is counted as failed. The pass goes on with the others.
- Each pass logs `blob sweep finished` with the numbers `erased`, `erased_staging`, `raw_archives_without_row`, `failed`, `unrecognized` and `older_than_database`, without a digest or a path. `chatgpt_archive_swept_blobs_total` counts the erased blobs. A pass that the database or the store stops logs `blob sweep deferred`, and the next one looks again.

## Backend

What storing means (digest, reference, immutability) is separate from where the bytes are. The file-system backend sits behind an internal interface, so a remote object store can replace it without a change to callers or references. No caller may depend on the directory layout.

Tests: `crates/chatgpt-archive/tests/blob_store.rs`, `crates/chatgpt-archive/tests/blob_sweep.rs`, `services/chatgpt-archive/tests/blob_sweep.rs`.
