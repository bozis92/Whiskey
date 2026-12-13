# Whiskey v0.1.1 · Sunlight and shadow hotfix

**Whiskey v0.1.1** fixes the flickering black squares that could appear across sunlit railings, docks and trees. This update brings the [VODKA v0.7.0](https://github.com/skuza-oss/vodka/releases/tag/v0.7.0) engine to Whiskey and keeps the Bourbon launcher and signed updates.

## Visual hotfix

- Restored natural sunlight and shadows on the affected surfaces. The black squares were gone in our waterfront retest at native 3840 × 2160 with hardware ray tracing on, upscaling off and frame generation off.
- Improved shader handling when cache writes fail and preloaded additional graphics pipelines to reduce first-use stalls.
- Validated 25,753 translated shaders. All 94 active replacement shaders loaded successfully.

## Optional music

**PC Setup → Spotify Radio → View on GitHub** opens [LARP-SpotifyRadio v2.0.1 by alexguale0508](https://github.com/alexguale0508/LARP-SpotifyRadio/releases/tag/v2.0.1). This third-party project supports Spotify desktop, YouTube Music via YTMDesktop and local music. Installation is separate and optional. Whiskey compatibility is unverified.

## Get Whiskey

Already using v0.1.0? Choose **Check updates** in the launcher, then **Update & Restart**. Allow time for shader preparation on the first launch.

**[Download for Windows x64](https://github.com/nerofrizzy/Whiskey/releases/download/v0.1.1/whiskey-win64.zip)** · [Full source](https://github.com/nerofrizzy/Whiskey/releases/download/v0.1.1/whiskey-source.zip) · [Signed checksums](https://github.com/nerofrizzy/Whiskey/releases/download/v0.1.1/SHA256SUMS.txt)

Created by [@frizzynero on X](https://x.com/frizzynero). Credit goes to Skuza and Vodka for the foundation.
