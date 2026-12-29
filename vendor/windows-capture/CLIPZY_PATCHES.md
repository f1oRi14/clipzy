# clipzy local patches

Upstream crate: `windows-capture` 2.0.1  
Repository: https://github.com/NiiightmareXD/windows-capture  
Source archive commit: `c7d106448eb9d9b251345c39047711e1cd408ae2`

Intentional local changes maintained by clipzy:

- `src/graphics_capture_api.rs`: initial WGC frame-pool creation and size-change recreation both use `FRAME_POOL_BUFFER_COUNT` (`i32`) set to `2`, rather than the upstream literal `1`.
- `src/graphics_capture_api.rs`: `MinUpdateInterval` and `DrawBorderSettings::WithoutBorder` are best-effort hints. When the Windows build does not expose them, or refuses to hide the border, capture starts with the system defaults instead of returning an error. `DrawBorderSettings::WithBorder` stays strict.
- `src/d3d11.rs`: adds the WARP driver type, `D3dDeviceType`, and `create_d3d_device_for_capture()`. Normal capture prefers a hardware D3D11 device with video support, retries hardware BGRA-only creation, and finally uses WARP. `WINDOWS_CAPTURE_FORCE_WARP=1` bypasses the hardware attempts for diagnostics.
- `src/capture.rs`: both regular and free-threaded WGC startup use the capture-device factory and expose the selected `D3dDeviceType` through `Context`. The `DirectXError` wrapper names `crate::d3d11::Error` explicitly so the path resolves from this module.

The D3D11 WARP route is a capture-device fallback only. clipzy must use its CPU readback and software H.264 encoder path when `Context.device_type` is `Warp`; WARP is not treated as a hardware video encoder.

The original MIT license and crate metadata are retained. The workspace excludes this vendored package as an independent member and consumes it as a path dependency pinned to version `=2.0.1`.
