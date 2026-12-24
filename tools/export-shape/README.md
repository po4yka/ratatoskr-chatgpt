# Export shape

`export_shape.py` describes the structure of a real ChatGPT or Claude export, so that a parser can be written without the export itself. You run it on your own computer. It needs Python 3.9 or later and nothing else, makes no network request, and extracts nothing to the disk.

## Run it

1. Copy `export_shape.py` out of the checkout, or run it from there. Keep the export and the output outside every Git checkout.
2. Run it once for each provider, on the ZIP or on the folder that you extracted from it:

   ```bash
   python3 -I export_shape.py ~/Downloads/chatgpt-export.zip --output ~/Downloads/chatgpt-shape.json
   python3 -I export_shape.py ~/Downloads/claude-export.zip --output ~/Downloads/claude-shape.json
   ```

3. Read the output file from start to end, with the list in [Check before you share it](#check-before-you-share-it).

An export of several hundred megabytes can take a minute or more. The script reads the JSON as a stream, so it does not hold the export in memory. It never overwrites an output file.

## What the output holds

`files` has one entry for each file name pattern:

| Field | Meaning |
|---|---|
| `pattern` | The path with placeholders, for example `conversations-<number>.json` or `<uuid>/audio/<text>.wav`. Files with the same pattern share one entry |
| `files`, `kinds`, `sizes` | How many files, what they are by their first bytes or extension, and their size classes |
| `problems` | Why a file was not read completely: `invalid JSON`, `not UTF-8`, `can not be read` (damaged or encrypted), `link, not followed`, `nested too deeply`, `over the read limit`. The paths before the error stay in the entry, and their `absent` counts can then be too high |
| `json.documents` | How many JSON values the files hold. More than `files` means JSON lines |
| `json.paths` | One record for each path |

A path record holds only counts and classes:

| Field | Meaning |
|---|---|
| `path` | `$` is the root, `[]` an item of an array, `.<JSON in string>` the content of a string that is itself JSON |
| `count`, `types` | How often the path occurs, and with which types. `types.null` is the null count |
| `absent` | How many of the parent objects do not have the key |
| `array_length` | The shortest and the longest array |
| `keys_per_object` | For a placeholder: the smallest and the largest number of such keys in one object that has any |
| `string_length` | Length classes, in characters |
| `formats` | A class such as `uuid`, `prefixed id`, `unix seconds`, `ISO 8601 date-time, Z, 6 fraction digits`, `URI https`, `email address` or `text` |
| `values` | Only for the listed keys below |

`max_depth` is the deepest described path. `paths_not_shown` counts what did not fit the limits: 32 levels, 500 keys of one object, 20,000 paths, 6 MiB of paths. It is 0 for a normal export.

## Keys

A key can be personal text, because some objects are dictionaries. So a key is printed only when every word of it is in the list `KEY_WORDS` of the script, which holds general schema words such as `message`, `create` and `time`. Every other key becomes a placeholder: `<uuid>`, `<id>`, `<number>`, `<date>`, `<uri>`, `<empty>`, `<text>`, or `<name withheld>` when it looks like the name of a field. All keys of one object with the same placeholder share one path.

A field that the provider added can therefore appear as `<name withheld>`. When a parser needs it, find its name in your export. If it is a field and no personal text, run the script again with `--allow-key NAME`. The output records these names in `allowed_keys`.

A file name follows the same idea with the shorter list `NAME_WORDS`.

## Values

A parser needs a few closed vocabularies. The script prints the value of these keys and of no other:

<!-- VOCABULARY_KEYS -->
`channel`, `content_type`, `file_type`, `gizmo_type`, `media_type`, `message_type`, `mime_type`, `reasoning_status`, `role`, `sender`, `status`, `textdoc_type`, `type`

The value must also match `^[a-z0-9_./-]{1,40}$`. Every other value counts as `other`. These cases count as `other` too, although they match:

- the value has no letter, has five digits in a row, or has the form of an identifier, a time or an address;
- the path has more than 40 different values, so it is no closed vocabulary;
- the value is in JSON inside a string, or below a placeholder other than `<uuid>` and `<id>`;
- the value is below one of these keys, where a person or a tool chose the fields:

<!-- FREE_FORM_KEYS -->
`args`, `arguments`, `input`, `kwargs`, `output`, `parameters`, `params`, `result`, `structured_content`

## Check before you share it

The script can not know what is private to you. Look for these things:

1. Every `pattern`: no title, name or project of yours.
2. Every `path`: only field names and placeholders. A dictionary of yours whose keys are general words, such as `project`, would show them.
3. Every `values` block: only technical words such as `user` or `text`. A single lower-case word that you typed could pass the rule if the provider stores it under a listed key.
4. The counts: they say how many conversations, messages and files you have, and how long the longest array is.
5. Search the file for your name, your email address, your employer and the title of a recent conversation.

When something is wrong, do not share the file, and do not paste the private text into an issue. Say which path or rule let it through.

## When it stops

The script writes no output and exits with 2 when the input does not exist, is no readable ZIP or has no files, when a ZIP has an unsafe path, a link or more than 200,000 entries, or when the output file exists already. It checks all paths of a ZIP before it reads the first entry. A single file that can not be read does not stop it.

## Tests

```bash
python3 -m unittest discover -s tools/export-shape
```

The tests build synthetic exports of both providers with marker strings in every place, and prove that no marker reaches the output or the terminal.
