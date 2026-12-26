# Android hardware bitmap lifetime on Apple hosts

Mac Dev, ARM64 Guest, Android 13, Trebuchet, ANGLE over MoltenVK.
The browser shortcut remained in both the launcher's model and the app drawer.
Its PNG and click target were intact. The icon could disappear on a browser
launch and Home round trip without moving or deleting any shortcut.

## Reproduction and control

Temporarily instrument the Android Vulkan HAL at AHardwareBuffer import,
release and presentation. Identify the 135 × 135 bitmap by its content,
since the producer and consumer have different Vulkan handles. Count the
blue pixels in the icon region of an Android screenshot. Counting distinct
colors also counts the wallpaper gradient and misses a completely blank icon.

* With the old monitor, the uploader imported a buffer, the renderer imported
  the same buffer, then the uploader released its import. The home icon went
  from 9,684 blue pixels to zero after returning from the browser. The drawer
  also had zero. The buffer still had 14,120 nontransparent pixels and its
  checksum was unchanged through frame 185. Six controls with the uploader
  released before the second import retained the icon.
* The Apple plane cache returned one Metal texture per device. MoltenVK adds
  the texture to its residency set on import and removes it on image teardown.
  A direct Metal test adding the same texture twice and removing it once
  measured one allocation before removal and zero afterward. Two independent
  textures over the same IOSurface measured two then one, with the surviving
  texture still resident.
* With independent imports and the same Guest template, two launcher starts
  exhibiting the overlapping order passed three browser round trips in total.
  Home retained 9,684 blue pixels and the drawer retained 7,159. The second
  sample retained the bitmap through frame 222. Restored the original HAL,
  restarted the launcher and verified another browser round trip.
* The single-context EGL overlap test alone passes on both versions. It
  checks the API contract but cannot replace the texture identity test or
  the real launcher lifecycle. The identity regression runs in trames-graphics.
  Linux ARM64 musl and iOS ARM64 checked with trames-vulkan. No iPad device
  or Windows runtime result is implied.

Keep the shared storage and separate each Vulkan import's texture lifetime.
Presentation alone can reuse a single texture over successive frames. No
launcher changes, icon cache invalidation or per-frame readback are required.
