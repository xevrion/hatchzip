# dmgbuild settings for HatchZip-<arch>.dmg, read by build-dmg.sh:
#
#   dmgbuild -s packaging/macos/dmg-settings.py -D app=path/to/HatchZip.app \
#       HatchZip dist/HatchZip-aarch64.dmg
#
# dmgbuild writes the window's .DS_Store itself, so this needs no Finder,
# AppleScript or logged in session. The window's size and the icons' places
# come from dmg-background/layout.json, which dmg-background/make.py draws
# the background from. Paths are from the repository root, where
# build-dmg.sh runs.
#
# dmgbuild runs this file with `defines` set to the -D values.
# ruff: noqa: F821

import json
import subprocess

with open("packaging/macos/dmg-background/layout.json") as f:
    layout = json.load(f)

app = defines["app"]

format = "UDZO"
filesystem = "HFS+"

files = [app]
symlinks = {"Applications": "/Applications"}
hide_extensions = ["HatchZip.app"]

# The volume's icon in Finder and on the desktop.
icon = "assets/icon/hatchzip.icns"
# The 1x and 2x images in one TIFF.
background = "packaging/macos/dmg-background/background.tiff"

# Finder counts the title bar in the window's height, so this is the
# layout's height plus the 28 point title bar of macOS 11 to 15; macOS 26's
# is 32 points, and leaves 396 to see. The image is taller than either, and
# than the window scrolled down to the hidden files, so it always reaches
# the bottom edge; Finder doesn't scroll to show the rest of a background.
window_rect = ((200, 120), (layout["width"], layout["height"] + 28))
default_view = "icon-view"
show_toolbar = False
show_status_bar = False
show_tab_view = False
show_pathbar = False
show_sidebar = False
include_list_view_settings = False

arrange_by = None
label_pos = "bottom"
icon_size = layout["icon_size"]
text_size = layout["text_size"]

# Icon centres. The background and volume icon files are hidden, and also
# kept below the window, for those who have Finder show hidden files; they
# see a scrollbar, but nothing over the layout. Below and in line with the
# visible icons, since Finder scrolls the window sideways to fit an icon
# past its right edge.
hidden = [".background.tiff", ".VolumeIcon.icns"]
icon_locations = {
    "HatchZip.app": (layout["app_x"], layout["icon_y"]),
    "Applications": (layout["applications_x"], layout["icon_y"]),
    hidden[0]: (layout["app_x"], layout["hidden_y"]),
    hidden[1]: (layout["applications_x"], layout["hidden_y"]),
}


def create_hook(mount_point, options):
    # Dot names hide them from Finder, chflags from everything else that
    # lists a folder the way Finder does.
    subprocess.run(["chflags", "hidden"] + [f"{mount_point}/{name}" for name in hidden], check=True)
