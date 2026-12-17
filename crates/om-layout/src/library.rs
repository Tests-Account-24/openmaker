//! Images embedded in the file's library, rather than application resources.
use std::collections::{BTreeMap, BTreeSet};

use om_hbam::{serial, KeyTree};

use crate::{Layout, LayoutObject, ObjectStyle, StyleSet};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LibraryImageFormat {
    Svg,
    Png,
    Jpeg,
    Gif,
    Bmp,
    Tiff,
    WebP,
}

impl LibraryImageFormat {
    pub fn mime_type(self) -> &'static str {
        match self {
            Self::Svg => "image/svg+xml",
            Self::Png => "image/png",
            Self::Jpeg => "image/jpeg",
            Self::Gif => "image/gif",
            Self::Bmp => "image/bmp",
            Self::Tiff => "image/tiff",
            Self::WebP => "image/webp",
        }
    }

    pub fn extension(self) -> &'static str {
        match self {
            Self::Svg => "svg",
            Self::Png => "png",
            Self::Jpeg => "jpg",
            Self::Gif => "gif",
            Self::Bmp => "bmp",
            Self::Tiff => "tiff",
            Self::WebP => "webp",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LibraryImage {
    pub format: LibraryImageFormat,
    /// The original encoded image stream. No vendor application asset is used.
    pub data: Vec<u8>,
}

/// The library items `object` shows as a button's, popover button's or
/// graphic's `libraryKey`: the uses FileMaker counts (layout-model.md 10.8).
pub fn library_keys(object: &LayoutObject) -> impl Iterator<Item = u64> {
    [
        object.button.as_ref().map(|b| b.library_key),
        object.popover_button.as_ref().map(|b| b.library_key),
        object.graphic.as_ref().map(|g| g.library_key),
    ]
    .into_iter()
    .flatten()
    .filter(|key| *key != 0)
}

/// The library items `layout` shows or its style cascade can draw: its
/// objects' [`library_keys`], and the images ([`StyleSet::library_images`],
/// at most 16 a property) in its objects' styles and conditional formats,
/// its parts' styles, its own styles and its theme's.
fn shown_keys(layout: &Layout) -> BTreeSet<u64> {
    fn local(style: &Option<ObjectStyle>) -> Option<&StyleSet> {
        style.as_ref()?.local_styles.as_ref()
    }
    let mut styles = Vec::new();
    for object in &layout.objects.objects {
        styles.extend(local(&object.style));
        let conditions = object.calcs.conditions.iter();
        styles.extend(conditions.filter_map(|format| local(&format.condition.style)));
    }
    for part in &layout.parts {
        styles.extend([&part.style, &part.alt_style].into_iter().filter_map(local));
    }
    let def = layout.def.as_ref();
    if let Some(def) = def {
        let own = [&def.background_style, &def.box_style, &def.table_grid_style];
        styles.extend(own.into_iter().filter_map(local));
    }
    let themes = def.and_then(|def| def.local_styles.as_ref());
    for theme in themes.into_iter().chain([&layout.theme_styles]) {
        let sets = theme.type_styles.iter().chain(&theme.custom_styles);
        styles.extend(sets.filter_map(|set| set.styles.as_ref()));
    }
    layout
        .objects
        .objects
        .iter()
        .flat_map(library_keys)
        .chain(styles.into_iter().flat_map(StyleSet::library_images))
        .collect()
}

pub(crate) fn decode_images(tree: &KeyTree<'_>, layout: &Layout) -> BTreeMap<u64, LibraryImage> {
    let Some(library) = tree.at(&[31, 5]) else {
        return BTreeMap::new();
    };
    let mut keys = shown_keys(layout);
    // One pass over the members, not a search for each key: a layout's
    // styles can name many. It ends once every key is found, so a layout
    // that shows no library image decodes no member.
    let mut images = BTreeMap::new();
    for member in &library.children {
        if keys.is_empty() {
            break;
        }
        let Some(key) = serial::decode(member.segment.0) else {
            continue;
        };
        // The first member with the key, as a search would find.
        if !keys.remove(&key) {
            continue;
        }
        // DBLibraryMember stores each binary stream directly under its member
        // using the four-byte QuadChar as the key. Chunked HBAM values are
        // assembled here before passing their exact image bytes to the view.
        // Prefer a vector original to any raster preview present in the file.
        let image = member
            .get(u64::from(u32::from_be_bytes(*b"SVG ")))
            .and_then(|node| node.assembled())
            .and_then(|data| decode_stream(&data))
            .or_else(|| {
                member
                    .children
                    .iter()
                    .filter_map(|node| {
                        let data = node.assembled()?;
                        decode_stream(&data)
                    })
                    .next()
            });
        if let Some(image) = image {
            images.insert(key, image);
        }
    }
    images
}

fn decode_stream(data: &[u8]) -> Option<LibraryImage> {
    let format = if data.starts_with(b"\x89PNG\r\n\x1a\n") {
        LibraryImageFormat::Png
    } else if data.starts_with(&[0xff, 0xd8, 0xff]) {
        LibraryImageFormat::Jpeg
    } else if data.starts_with(b"GIF87a") || data.starts_with(b"GIF89a") {
        LibraryImageFormat::Gif
    } else if data.starts_with(b"BM") {
        LibraryImageFormat::Bmp
    } else if data.starts_with(b"II\x2a\0") || data.starts_with(b"MM\0\x2a") {
        LibraryImageFormat::Tiff
    } else if data.starts_with(b"RIFF") && data.get(8..12) == Some(b"WEBP") {
        LibraryImageFormat::WebP
    } else {
        let text = std::str::from_utf8(data)
            .ok()?
            .trim_start_matches('\u{feff}')
            .trim_start();
        if !text.starts_with("<svg") && !text.starts_with("<?xml") && !text.starts_with("<!--") {
            return None;
        }
        let start = text.find("<svg")?;
        if !text
            .as_bytes()
            .get(start + 4)
            .is_some_and(|byte| byte.is_ascii_whitespace() || matches!(*byte, b'>' | b'/'))
        {
            return None;
        }
        LibraryImageFormat::Svg
    };
    Some(LibraryImage {
        format,
        data: data.to_vec(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::style::{ComponentStyle, Property, TypeStyle};
    use crate::{ButtonObject, RawField, RawValue};
    use om_hbam::{KeySegment, Node};

    fn node<'a>(key: &'a [u8], value: Option<&'a [u8]>, children: Vec<Node<'a>>) -> Node<'a> {
        Node {
            segment: KeySegment(key),
            value,
            push: !children.is_empty(),
            children,
        }
    }

    #[test]
    fn library_images_are_referenced_and_chunked_originals_are_reassembled() {
        let svg = b"<svg xmlns='http://www.w3.org/2000/svg'><path d='M0 0L8 4L0 8'/></svg>";
        let length = (svg.len() as u32).to_be_bytes();
        let tree = KeyTree {
            root: node(
                &[],
                None,
                vec![node(
                    &[31],
                    None,
                    vec![node(
                        &[5],
                        None,
                        vec![
                            node(
                                &[1],
                                None,
                                vec![node(
                                    b"SVG ",
                                    None,
                                    vec![
                                        node(&[0], Some(&length), vec![]),
                                        node(&[1], Some(&svg[..30]), vec![]),
                                        node(&[2], Some(&svg[30..]), vec![]),
                                    ],
                                )],
                            ),
                            node(&[2], None, vec![node(b"SVG ", Some(b"<svg/>"), vec![])]),
                            node(&[3], None, vec![node(b"SVG ", Some(b"<svg/>"), vec![])]),
                            node(&[4], None, vec![node(b"SVG ", Some(b"<svg/>"), vec![])]),
                            node(&[5], None, vec![node(b"SVG ", Some(b"<svg/>"), vec![])]),
                            node(&[6], None, vec![node(b"SVG ", Some(b"<svg/>"), vec![])]),
                            node(
                                &[0x80, 0x48],
                                None,
                                vec![node(b"SVG ", Some(b"<svg/>"), vec![])],
                            ),
                        ],
                    )],
                )],
            ),
        };
        // A style's image alone: an object's background image
        // (`backgroundImageVal`, field 18) and the theme's border image
        // (`imageVal`, 12). An image that does not read, one without a
        // member, one whose type is none (0) and one whose last key is 0
        // show none; member 2 is not referenced. Member 6 is only the 17th
        // layer of a second object, past the cap.
        let styles = |field, images: &[&[u8]]| StyleSet {
            components: vec![ComponentStyle {
                component: 1,
                state: 1,
                properties: vec![Property {
                    id: 1,
                    other: images
                        .iter()
                        .map(|image| RawField {
                            number: field,
                            value: RawValue::Bytes(image.to_vec()),
                        })
                        .collect(),
                    ..Default::default()
                }],
                ..Default::default()
            }],
            ..Default::default()
        };
        let mut layout = Layout::default();
        layout.objects.objects = [1, 200]
            .into_iter()
            .map(|library_key| LayoutObject {
                button: Some(ButtonObject {
                    library_key,
                    ..Default::default()
                }),
                ..Default::default()
            })
            .collect();
        layout.objects.objects.push(LayoutObject {
            style: Some(ObjectStyle {
                local_styles: Some(styles(
                    18,
                    &[
                        &[0x08, 0x02, 0x18, 0x03],
                        &[0x18],
                        &[0x08, 0x00, 0x18, 0x05],
                        &[0x18, 0x05, 0x18, 0x00],
                        &[0x18, 9],
                    ],
                )),
                ..Default::default()
            }),
            ..Default::default()
        });
        let mut layers: Vec<&[u8]> = vec![&[0x18, 0x03]; 16];
        layers.push(&[0x18, 0x06]);
        layout.objects.objects.push(LayoutObject {
            style: Some(ObjectStyle {
                local_styles: Some(styles(18, &layers)),
                ..Default::default()
            }),
            ..Default::default()
        });
        layout.theme_styles.custom_styles.push(TypeStyle {
            styles: Some(styles(12, &[&[0x18, 0x04]])),
            ..Default::default()
        });
        let images = decode_images(&tree, &layout);
        assert_eq!(images.keys().copied().collect::<Vec<_>>(), [1, 3, 4, 200]);
        assert_eq!(images[&200].format, LibraryImageFormat::Svg);
        assert_eq!(images[&200].data, b"<svg/>");
        assert_eq!(images[&3].data, b"<svg/>");
        assert_eq!(images[&1].format, LibraryImageFormat::Svg);
        assert_eq!(images[&1].data, svg);
        // The cascade gives Browse the object's layers that read, in
        // order; a key without a member draws nothing.
        let drawn = |index| layout.object_style(&layout.objects.objects[index], 1, 1);
        assert_eq!(drawn(2).background_images, Some(vec![3, 9]));
        assert_eq!(drawn(3).background_images, Some(vec![3; 16]));
    }

    #[test]
    fn decode_from_tree_hydrates_button_images_and_tolerates_missing_library() {
        // Only the popover button references the second image.
        let store = [
            0x12, 9, 8, 10, 16, 7, 0x82, 1, 2, 0x20, 1, // buttonObj
            0x12, 9, 8, 14, 16, 8, 0x8a, 1, 2, 0x20, 2, // popoverButtonObj
        ];
        let image = b"<?xml version='1.0'?><svg xmlns='http://www.w3.org/2000/svg'></svg>";
        let layout = node(
            &[4],
            None,
            vec![node(
                &[5],
                None,
                vec![node(&[2], None, vec![node(&[7], Some(&store), vec![])])],
            )],
        );
        let mut tree = KeyTree {
            root: node(&[], None, vec![layout]),
        };
        assert!(Layout::decode_from_tree(&tree, 2)
            .unwrap()
            .unwrap()
            .library_images
            .is_empty());
        tree.root.children.push(node(
            &[31],
            None,
            vec![node(
                &[5],
                None,
                vec![
                    node(&[1], None, vec![node(b"SVG ", Some(image), vec![])]),
                    node(&[2], None, vec![node(b"SVG ", Some(b"<svg/>"), vec![])]),
                ],
            )],
        ));
        let layout = Layout::decode_from_tree(&tree, 2).unwrap().unwrap();
        assert_eq!(layout.library_images[&1].data, image);
        assert_eq!(layout.library_images[&2].data, b"<svg/>");
        assert_eq!(
            layout.library_images[&1].format.mime_type(),
            "image/svg+xml"
        );
    }

    #[test]
    fn unknown_streams_and_malformed_image_signatures_are_not_images() {
        for value in [
            b"metadata".as_slice(),
            b"<svgarbage>",
            b"\xff<svg>",
            b"RIFF1234NOPE",
        ] {
            assert_eq!(decode_stream(value), None);
        }
        for (bytes, format) in [
            (b"<svg/>".as_slice(), LibraryImageFormat::Svg),
            (b"\x89PNG\r\n\x1a\ndata", LibraryImageFormat::Png),
            (b"\xff\xd8\xffdata", LibraryImageFormat::Jpeg),
            (b"GIF89adata", LibraryImageFormat::Gif),
            (b"BMdata", LibraryImageFormat::Bmp),
            (b"II\x2a\0data", LibraryImageFormat::Tiff),
            (b"RIFF1234WEBPdata", LibraryImageFormat::WebP),
        ] {
            assert_eq!(decode_stream(bytes).unwrap().format, format);
        }
    }
}
