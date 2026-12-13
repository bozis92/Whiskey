# Disabled replacements

These hand-written mesh shaders shipped in v0.4.6–v0.4.8 and are not built or shipped since v0.4.9,
because they cause vertex explosions on palms, plants and ground cover (issue #16). The layer uses
its own translated shader for these hashes instead.

- `adc5c689b0552cc2` rigid prop foliage, `89a622617919c92a` skinned prop foliage (both use `foliage_mesh_common.hlsli`)
- `a6a6702e5c2a8ba9` ground cover
- `b7a81f5b96f4ca93` PBR meshlet shader (removed with the others in the user test that cleared the bug; not shown to be faulty)

Known bug (foliage_mesh_common.hlsli and a6a6702e): in packed meshlet groups (`packShift != 0`) the
meshlet is chosen from the vertex-side index `subV`, but the triangle side indexes that meshlet's
triangle list with `localP`/`subP`, and strides use each meshlet's own counts instead of the pack
counts. Triangles then join vertices of the wrong meshlet. Fix that, verify against the translated
shader (LARP_SHADER_SAVE) at the gas station with plants, and only then move a file back to `../replace/`.
