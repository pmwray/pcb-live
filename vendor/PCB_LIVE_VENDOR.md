# Vendored: KiCadRoutingTools

`KiCadRoutingTools/` is https://github.com/drandyhaas/KiCadRoutingTools (MIT, see its `LICENSE`) at upstream commit `ecf659c` (v0.24.3), exported with `git archive` (tracked files only), plus the local changes below. pcb-live builds `rust_router` from here as a path dependency, with no network access (SPEC 2.3).

## Local changes

1. **`py_router/autoroute.py`: `KRT_CLOSED_PLANES`.** This was patched before vendoring, for the A500 board. `KRT_CLOSED_PLANES=In1.Cu` (comma-separated) keeps later routing passes from crossing those plane layers. Unset, it behaves like upstream.

2. **`rust_router`: optional Python bindings.** These changes are for `pcb-router` (SPEC 9.3).
   - `Cargo.toml`:
     - adds a default `python` feature, with `pyo3`, `numpy` and `mimalloc` optional under it;
     - sets `crate-type = ["cdylib", "rlib"]`.
   - `lib.rs` compiles these only with `python`: the pymodule, `identify_blocking_obstacles`, the numpy kernel modules (`lane_search`, `placement_kernels`, `pair_search`, `geometry_kernels`), `pose_router`, `dubins` and the mimalloc allocator.
   - `router.rs` and `obstacle_map.rs` keep pyo3's attributes as upstream wrote them. Only a few things change:
     - `#[pyclass]` and `#[pymethods]` become `cfg_attr(feature = "python", ...)`.
     - Methods taking numpy arrays, `route_multi`, `route_with_frontier`, `add_stub_proximity_costs_grouped` and `clone` (`py_clone`) are compiled only with `python`.
     - The `GridRouter` and `GridObstacleMap` constructors move to plain `impl` blocks, so they exist without Python. Python reaches them through `py_new` wrappers that keep the original `#[new]` and `#[pyo3(signature)]` attributes.
     - `num_layers`' `#[pyo3(get)]` becomes a `#[getter]` method.

   KRT's own build (`build_router.py`, default features) is unchanged. `cargo check` in `rust_router/` with default features passes.

3. **`rust_router/src/router/live.rs` (new): `LiveSearch`.** It runs the same `GridSearch::step` that `route_multi` loops over, one open-set pop at a time. It also exposes the expanded cell, the open set and the best path to any cell. The search itself is untouched, so a path found here is the path `route_multi` would return.

## Updating

To update, re-export a newer upstream commit and re-apply changes 1–3. The workspace `Cargo.toml` excludes `vendor/`, so `rust_router` keeps building as its own Cargo project.
