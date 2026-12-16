# File-contained layout images

`Layout::decode_from_tree` loads button, popover button and graphic images,
and those the layout's styles show, from the file's library. No FileMaker
application resource or icon is copied into OpenMaker. Hosted layout
downloads include catalog root **31** in addition to the layout, theme and
font catalogs.

The caller-supplied Contacts test database contains eight SVG library members.
Their key paths are `31/5/<library_key>/0x53564720`: the final four-byte key is
the QuadChar `SVG `. Values are original UTF-8 SVG streams, including XML
prologs. Some are ordinary leaf values; the globe at library key 4 has 1,175 bytes
stored in multiple HBAM chunks. `Node::assembled()` reconstructs that stream
before decoding.

This matches DBEngine's `DBLibrary::GetCatalogKeyPath` at `0x18c27ec`, which uses
`KLibrary`, and `DBLibraryMember::AddQuadToDataPos` at `0x18bfaec`, which adds the
requested QuadChar beneath the member. These are static symbol/disassembly
observations from the arm64 image described in [schema-path.md](schema-path.md) 5.7.
The numeric root and SVG path are verified against the real local file rather
than inferred from a symbol name. Other container-library arrangements remain
outside this decoder.

[O] In a synthetic FileMaker Pro 26.1.1 file, button `libraryKey` values
1, 2 and 125-127 matched their one-byte library member segments. Keys
128, 129 and 130 used `80 00`, `80 01` and `80 02`, respectively. FileMaker
drew the embedded and built-in SVG icons. Each stream used the four-byte
QuadChar `SVG ` beneath its member.
[Native measurement](https://github.com/OpenMaker-Dev/openmaker/issues/1017#issuecomment-7185360952).

[I] The matches support treating `libraryKey` as the logical library id
throughout the `HBSerialKey` range ([query-program.md](query-program.md)
2.6). OpenMaker decodes each member's segment to an id and matches it
against the ids the layout shows. For example, the synthetic decoder test
uses id 200 and the two-byte segment `80 48`.
FileMaker's mapping beyond the measured ids remains unverified.

[O] On one layout in a third-party file, three popover buttons
(`popoverButtonObj`, field 17 of the object) stored nonzero `libraryKey`
values in field 4. All three led to SVG members under `31/5` using the
serial encoding above. No ordinary button or graphic on the layout
referenced them. A FileMaker Pro Browse screenshot on macOS showed a
paperclip and three dots on two image-only buttons, and a list icon to
the right of a third button's label
([#1061](https://github.com/OpenMaker-Dev/openmaker/issues/1061)).
[I] A popover button references the same library as an ordinary button
whether or not another object uses that image. [U] The screenshot did
not establish the Pro version or the behavior for missing members.

`Layout.library_images` is keyed by the referenced `library_key`. It contains
only nonzero keys referenced by the layout's buttons, popover buttons or graphics,
or by an `Image.libraryKey` (Style.proto field 3, layout-model.md 6.6) in a
property's `imageVal` (field 12) or `backgroundImageVal` list (18) in a style
the layout's cascade can reach: its objects' local styles and conditional
formats, its parts', its own (`LayoutDef` background, box, table grid and
layout-level styles) and its theme's. [I] A style's key names the same
library as a button's; no file whose styles show a library image has been
read ([#1924](https://github.com/OpenMaker-Dev/openmaker/issues/1924)). An
image that does not decode, or names no member, loads nothing. Only a
property's first 16 images load, the layers Browse can draw, and of those
none whose `type` is stored as 0 (none) or whose last stored key is 0, as
protobuf reads a repeated scalar [I]. The layout edit refusals still count
every image that stores a nonzero key or does not decode.
Each `LibraryImage` retains the original encoded bytes and a format with MIME
type/extension helpers. SVG originals take precedence over a raster preview.
PNG/JPEG/GIF/BMP/TIFF/WebP fallback recognition uses image signatures rather
than guessing the meaning of an unknown library metadata key. Those fallback
formats are covered by synthetic decoding tests; the current test file verifies
SVG originals. Missing catalogs, missing members and unknown streams leave the
image absent without preventing the rest of the layout from opening.

In the Contacts file, the list's navigation button 7 refers to library key 1,
icon size 16 and display type 1. The details layout's Contacts back button 3 uses
key 3, size 13 and display type 4. The decoder exposes those original protobuf
values; placement/tint are rendering concerns.

Read-only inspection, without exporting any image or record content:

```sh
cargo run -p om-layout --example library_images -- '/path/to/file.fmp12'
OPENMAKER_CONTACTS_TEMPLATE='/path/to/file.fmp12' \
  cargo test -p om-layout --test rich_template -- --ignored
```
