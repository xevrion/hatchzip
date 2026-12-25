# Desktop app: native look

The desktop app (`crates/gui`) should look like an archive app made for the system it runs on: Archive Utility, Keka and The Unarchiver on a Mac, 7-Zip, NanaZip and WinRAR on Windows. Those apps are studied here for conventions only: sizes, spacing, where things go. Their names, icons and artwork are not used.

The style is picked at build time (`crates/gui/build.rs`): Cupertino on macOS, Fluent on Windows and Linux. `Theme.macos` and `Theme.linux` in `ui/theme.slint` select platform colors and sizes within those styles.

## Principles

1. The system's colors, type and controls first. Colors come from the style's `Palette`, which takes the system accent; HatchZip's own colors appear only in the space bar and the icon.
2. Dense and quiet. A file list fills the window edge to edge, like a file manager's. No cards around content, no illustrations, no large headlines.
3. Each thing said once. The archive's name is in the title bar, so it is not repeated as a heading. A state has one headline.
4. One default button per screen, at the end of the action row, bottom right on the Mac.
5. The space story is HatchZip's own: one line saying what was freed, and a small segmented bar (extracted, archive left, free) with a legend whose dots line up with the values.

## Measured values

macOS values were read from AppKit on macOS 27 (`NSColor` in the Aqua and Dark Aqua appearances, `NSFont.systemFontSize`, `NSButton` and `NSTableView` default sizes). Windows values are WinUI 3's published defaults.

| | macOS | Windows (Fluent) |
|---|---|---|
| Body text | 13 pt system font | 14 px Segoe UI Variable, falling back to Segoe UI |
| Caption | 11 pt | 12 px |
| Heading in a window | 13 pt bold (alert title) | 16 px semibold |
| Page title (Settings section) | 17 pt semibold | 20 px semibold (Subtitle) |
| Button height | 22 pt regular, 28 large | 32 px |
| List row / column header | 24 / 28 pt (`NSTableView`) | 30 / 32 px |
| Control radius | 6 | 4 |
| Sheet, dialog radius | 10 | 8 |
| Window margin | 20 | 20 |
| Window background | `#F0F0F0` / `#262626` (Cupertino style) | Mica base `#F3F3F3` / `#202020` |
| Content background | `#FFFFFF` / `#1E1E1E` (`controlBackgroundColor`) | `#FBFBFB` / `#1C1C1C` |
| Separator | black / white at 10% (`separatorColor`) | the same |
| Secondary text | black at 62% / white at 60% | black at 62% / white at 79% (`TextFillColorSecondary`) |
| Selected row | accent fill, white text | subtle fill, 3 px accent pill at the leading edge |
| Problem text | `#D70015` / `#FF6961` | `#C42B1C` / `#FF99A4` |
| Success glyph (never text) | `#28B84C` / `#30D158` | `#0F7B0F` / `#6CCB5F` |

Secondary text is a little stronger than AppKit's 50% on the Mac so 11 pt captions keep 4.5:1 on the window color (about 5.5:1 light, 6.4:1 dark).

The space bar keeps three colors: the accent for extracted files, the icon's gold `#F2B705` for the archive that is left, and the empty track for free space.

### Linux

The window uses Adwaita's light and dark backgrounds (`#FAFAFA` and `#242424`) around a white or `#1E1E1E` file list. The toolbar has 34 px controls with 6 px corners. Rows are 32 px high and selection uses a tint of the accent. Dialogs inside the window have 12 px corners. The compositor controls the outer frame so tiling, maximizing and resizing keep their usual behavior.

GNOME uses Cantarell where installed. Other desktops use the fontconfig default. The body and caption sizes match the Windows column.

## References

Public screenshots of each app, looked at for layout only.

- 7-Zip (Windows 11): menu bar, a toolbar of glyph-over-label buttons (Add, Extract, Test, Copy, Move, Delete, Info), an address bar with an up button, a dense list with Name and Size columns, and a status bar ("0 / 1 object(s) selected").
- NanaZip: a borderless glyph-only toolbar about 40 px tall, the address field, the list edge to edge with Name, Size, Modified and more columns at about 22 px a row, and a status bar with the selection count. Its Extract dialog puts "Extract to:" above the path field with a browse button, then options, then OK (default) and Cancel at the bottom right.
- WinRAR: a large glyph-over-label toolbar, a path bar, Name, Size, Type and Modified columns, a solid accent selection, and a status bar with totals.
- The Unarchiver: the progress window is one row per archive with a 48 px icon at the leading edge, "Extracting name" at body size, the bar, the current file in a small secondary caption and a round stop button at the trailing edge. Preferences use a segmented control on top and striped rows.
- A Mac archive browser in the same style as Keka: a glyph-over-label toolbar with a search field at the trailing end, a path bar, Name, Size, Packed Size, Modified columns with striped rows and an accent selection, and a status bar with the archive type.

What they share and HatchZip follows: the list is the window, the actions sit in a toolbar above it, the totals and selection go in one status line at the bottom, progress is a single compact row with a stop button, and nothing is decorated.

## Screens

### Start

The window's content color holds one drop panel: the 64 px app icon, "Drop an archive here" at page-title size, one line on what HatchZip does, Open archive (default) and Pack a folder, and the formats in a caption. Dragging an archive over the window turns the panel's edge to the accent. Recent runs sit under it as a grouped list: a check or pause glyph, the name, what it freed and its action. Settings is the gear at the top right; the right-click menu switch stays at the bottom.

### Archive view

- Toolbar (44 pt on the Mac, 48 px on Windows, like a command bar): Test, Extract selected (with a selection) and Open from archive (on an openable file) as borderless glyph and label buttons at the leading end; the filter field and the gear at the other.
- An encoding bar under it only for ZIPs whose names don't say their encoding.
- The file list, edge to edge: Name, Size and Modified columns with a hairline between headers, folders that open in place, Finder's alternating rows on the Mac. The Modified column is dropped below 760 px of window width. There is no Packed column: the engine does not record a per-entry compressed size (a 7z solid block has none), and a made-up number would be worse than none.
- The disk space plan as an inspector pane on the window color, separated by a hairline, not a card.
- Footer on the window color: destination, reserve and the two options, then a status line (what is selected, or what the archive holds) and the buttons, the default one last.

### Running and done

One compact panel replaces the list. While running: a heading, the progress bar with percent, amounts and rate, and the space bar. Once done: a status glyph and one headline ("Extraction complete"), the freed line, the space bar with aligned legend, and the destination; no progress bar. The footer under it holds only the message's detail and the buttons, never the same headline again.

### Right-click task window

The same panel at a small size: heading, detail, bar, buttons at the bottom right.

### Errors and not enough space

A status glyph, the headline in body bold, the reason in secondary text, the engine's words in a caption, and the way forward as the default button.

### Secondary windows

Settings keeps its sidebar, with the native selection (accent fill on the Mac, pill on Windows) and grouped rows. About is laid out like the systems' about panels: the app icon, the name, the version, the license, the link and Close. Updates, What's new and the update offer use page-title headings and the same button rows. The password, replace and pack prompts are sheets: the window dims, a card with the dialog radius, the title in heading style, buttons at the bottom right.

## Not done

- Merging the title bar with the toolbar on macOS (transparent title bar, full-size content view) is possible through winit's window attributes, but the result can't be checked without a real window on screen, and a mistake leaves content under the window buttons or a window that can't be dragged. Left for a change that can be checked on a Mac by hand.
- Windows requests [Mica](https://learn.microsoft.com/en-us/windows/win32/api/dwmapi/ne-dwmapi-dwm_systembackdrop_type) for the frame through winit. The software renderer draws opaque content, so the toolbar and footer use Mica's solid base colors. Windows versions without the backdrop attribute keep the standard frame.
- Button order on Windows: WinUI and NanaZip dialogs put the default button first (OK, then Cancel). Rows here keep one order on both systems, with the default last, except the start screen.
