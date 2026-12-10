# Test fixtures

## Screenshot fixtures

The grounding benchmark has 56 cases. Forty-three cases use 35 real captures, six use the bundled test editor, and seven place editor windows on larger canvases. One canvas has two separately titled windows with a Save button in each. The captures include small tool dialogs and a 3306 × 2235 browser screenshot. Cases include foreground and background windows, light and dark toolbars, localized menus, disabled controls, absent targets and ambiguous controls. Generated layouts include portrait, ultrawide and small-target examples.

[screenshots/cases.json](screenshots/cases.json) holds the application, OS, instruction and manually annotated candidate rectangles for each real screenshot. A target ID references one rectangle in the same case. A null target expects a refusal matching the annotated `expected_reason`. Rectangle coordinates are inclusive and in the original screenshot's pixels. The OS and app fields appear in benchmark output for filtering. The model receives the instruction and screenshot.

```sh
cargo build --locked
python3 scripts/benchmark-grounding.py --validate-only
python3 scripts/benchmark-grounding.py --suite screenshots --modes plain --output /tmp/screenshots.json
python3 scripts/benchmark-grounding.py --suite layouts --modes plain grid marks --output /tmp/layouts.json
```

The Python benchmark needs Pillow and DejaVu fonts. Inference also requires local Ollama with `qwen3-vl:4b-instruct` installed. Use `--suite editor --legacy-prompt` to repeat the original comparison, or `--cases NAME ...` to reduce the run. See [the earlier benchmark](../docs/grounding-benchmark.md) for scoring and model limitations. You can also pass `--fixture-image fixtures/screenshots/macos-hello.png` to the Rust executable to serve a single PNG through MCP. Screenshot fixtures work offline and all natural-language actions in fixture mode return previews.

These cases test perception from static images. Screen capture and input still require live tests on each operating system.

## OCR parser fixture

[grayscale16-key.png](ocr/grayscale16-key.png) is a generated two-pixel, 16-bit grayscale PNG with a transparency key of 30,000. It exercises reader rejection across Pillow versions, including versions that can read this format but cannot write it.

## Named web controls

[named-web-controls.html](named-web-controls.html) exercises accessibility lookup and clicks in Firefox. The test serves the fixture over loopback, starts a fresh browser profile and checks native form and link behavior in a private X11 session. Run it on Linux with the desktop test dependencies and Firefox installed. Set `DESKTOP_MCP_FIREFOX` if the browser executable is outside `PATH`.

```sh
export XDG_RUNTIME_DIR="$(mktemp -d)"
export GSETTINGS_BACKEND=memory
dbus-run-session -- xvfb-run -a -s '-screen 0 1024x768x24 -nolisten tcp' sh -eu -c '
  export DESKTOP_MCP_XVFB_DISPLAY="$DISPLAY"
  dbus-update-activation-environment DISPLAY XAUTHORITY
  cargo test --locked --features desktop atspi_describes_and_clicks_named_web_controls -- --ignored
'
```

## Sources and credits

The original nine PNGs below are stored unchanged from the linked Wikimedia Commons originals. The [additional 26 screenshots](screenshots/SOURCES.md) come from Wikimedia Commons and the official GIMP manual. The license listed for each screenshot applies to that asset. Preserve its credit, license and any notices on the source page when redistributing it. Use the bundled synthetic editor for examples that need no third-party screen contents. Some single-candidate annotations test placement or refusal and cannot measure selection between several marked controls. The benchmark draws grids or markers on temporary copies.

| Fixture | Capture | Credit and licence |
| --- | --- | --- |
| `ubuntu-gnome.png` | Ubuntu GNOME, Firefox and LibreOffice Writer | George Balatsos, [Free software screenshot](https://commons.wikimedia.org/wiki/File:Free_software_screenshot.png), [CC0 1.0](https://creativecommons.org/publicdomain/zero/1.0/). Shows [Greek Wikipedia's free software article](https://el.wikipedia.org/wiki/Ελεύθερο_λογισμικό). |
| `fedora-kde.png` | Fedora KDE Plasma, Firefox, GIMP, Dolphin, KCalc and VLC | Paowee, [Fedora Linux multitasking](https://commons.wikimedia.org/wiki/File:Fedora_Linux_multitasking.png), [GPL-2.0-or-later](licenses/GPL-2.0.txt). Shows [Wikipedia's computer multitasking article](https://en.wikipedia.org/wiki/Computer_multitasking). |
| `windows-audacity-light.png` | Windows 10, Audacity light toolbar in Russian | Sklart, [Audacity 2.2.2 Windows10 ru](https://commons.wikimedia.org/wiki/File:Audacity_2.2.2_Windows10_ru.png), [CC BY-SA 4.0](https://creativecommons.org/licenses/by-sa/4.0/) |
| `windows-audacity-dark.png` | Windows, Audacity dark toolbar during playback | Peter H Sampson, [Audacity Version 3 in Dark Theme](https://commons.wikimedia.org/wiki/File:Audacity_Version_3_in_Dark_Theme.png), [CC BY-SA 4.0](https://creativecommons.org/licenses/by-sa/4.0/) |
| `windows-writer.png` | Windows 8, LibreOffice Writer in German | Das Schäfchen and T§, LibreOffice by The Document Foundation, [LibreOffice Writer-Windows](https://commons.wikimedia.org/wiki/File:LibreOffice_Writer-Windows.png), [GFDL-1.2-or-later](licenses/GFDL-1.2.txt), without invariant sections or cover texts |
| `macos-cyberduck.png` | macOS, Cyberduck dark toolbar | Kerman-Sanjuan, [Cyberduck menu screenshot](https://commons.wikimedia.org/wiki/File:Cyberduck_menu_screenshot.png), [CC BY-SA 4.0](https://creativecommons.org/licenses/by-sa/4.0/) |
| `macos-dia.png` | macOS/XQuartz, Dia with Italian menus | Ashoppio, [Dia Screenshot](https://commons.wikimedia.org/wiki/File:Dia_Screenshot.png), [CC0 1.0](https://creativecommons.org/publicdomain/zero/1.0/) |
| `macos-hello.png` | macOS Sonoma, NAppGUI HelloWorld | Frang75, [HelloWorld macOS Sonoma](https://commons.wikimedia.org/wiki/File:HelloWorld_macOS_Sonoma.png), [CC BY-SA 4.0](https://creativecommons.org/licenses/by-sa/4.0/) |
| `macos-vivaldi.png` | macOS Sonoma, Vivaldi showing Wikipedia | Vivaldi Technologies, [Vivaldi Browser on macOS](https://commons.wikimedia.org/wiki/File:Vivaldi_Browser_on_macOS.png), [CC BY 4.0](https://creativecommons.org/licenses/by/4.0/). See the source page for Wikipedia content and marks. |

## Initial model check

On the CPU-only workspace, Qwen3-VL 4B Instruct found the expected target in four plain-screenshot runs spanning Fedora, Windows, macOS and the generated portrait layout. The fifth run, using Vivaldi at 3306 × 2235, hit Ollama's context limit. Ollama reported a 4,249-token input with the runtime configured for 4,096 tokens. With an 8,192-token context window, the same screenshot produced a point inside the Search button in 188.46 seconds. The [raw results](../docs/grounding-expanded-smoke.json) include both runs.

If your Ollama server has a 4,096-token context window, start the benchmark server with `OLLAMA_CONTEXT_LENGTH=8192 ollama serve` to give the largest fixture room. This changes the benchmark server configuration. The screenshots keep their native dimensions.

Simulated model responses verified scoring and coordinate conversion across all 165 case and overlay combinations. The real-model results above cover the selected plain-screenshot cases from the original set.

For the warm-model timing comparison, use `--max-edge 960`, `1280` or `1600` to set the Rust resolver's first-view longest edge. Each fixture enters Rust at native resolution. Smaller overviews stay at native size. The benchmark checks the dimensions of the first PNG in the Ollama request against the configured edge and scores the returned coordinates directly in native pixels. Use `--model TAG` to compare installed models. See the [historical resolution and latency measurements](../docs/grounding-resolution.md).

The default first-view edge is 960 pixels. The benchmark records each image size, whether the model requested detail autonomously, the result after detail and end-to-end latency. To test the crop path on duplicate controls, run `--suite layouts --modes plain --cases editor-two-windows-save --probe-crop 122 564`. This supplies a crop centered on the left window’s Save button. The retry sends one PNG with the original overview above the native crop. For this fixture the wire image is 960 × 844 pixels and the crop is 720 × 480. The report records both panel rectangles in canvas pixels as `crop_view_layout`. A correct refusal still requires identifying the ambiguity across both windows. Omit `--probe-crop` to test the model’s own decision to ask for detail. To reproduce a historical single-view result exactly, use the Rust binary and benchmark script at the commit that recorded it.
