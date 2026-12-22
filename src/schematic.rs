//! OpenIC ChipViewer Native Schematic JSON (`*.sch.json`) specification & local validator.
//!
//! Enables any AI Agent or IC designer to synthesize a TedBrain ChipViewer-renderable
//! Virtuoso-style schematic directly from SPICE/Spectre netlists, verify its structural
//! integrity, embedded `chip-viewer.pdk-style/1` palette, hierarchical double-click
//! `openicHitBoxes`, commercial-PDK redaction safety, and subcircuit coverage against
//! the source netlists before publishing to Gallery (benchmark reports) or ChipHub.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use regex::Regex;
use serde::Serialize;
use serde_json::Value;

use crate::models::{OicError, Violation};
use crate::redact;

const MAX_SCHEMATIC_JSON_BYTES: u64 = 32 * 1024 * 1024;

pub const SCHEMATIC_SPEC_MARKDOWN: &str = r#"# OpenIC ChipViewer Schematic JSON (`*.sch.json`) Specification

Generate a clean, interactive Virtuoso-style schematic directly from SPICE (`.sp`/`.spi`/`.cir`) or Spectre (`.scs`) netlists so **OpenIC ChipHub** and **OpenIC Gallery** render it natively in **TedBrain ChipViewer Cloud SDK** (with multi-cell switching, Virtuoso double-click drill-down, and side-by-side netlist inspection).

## 1. File Naming & Where to Register

- Filename suffix: `*.sch.json` (or `*.sch.json.gz` for large hierarchies). **Any directory path inside the repository is allowed** (e.g. alongside the existing netlist or under `.openic/`) — never reorganize the author's existing repo layout; simply point `openic.design.json` to the actual relative path.
- **ChipHub open-source project (`openic.design.json`)**:
  ```json
  {
    "id": "sch-top",
    "role": "schematic",
    "format": "chipviewer-json",
    "files": ["<repo-relative-dir>/<top_cell>.sch.json"],
    "select": { "type": "cell", "name": "<top_cell>" }
  }
  ```
- **Open-PDK Benchmark Report (Gallery)**:
  ```bash
  oic schematic check <path/to/top_cell.sch.json> --netlist <path/to/top_cell.scs>
  oic report submit --url https://github.com/<user>/<repo>/blob/<40-sha>/report.md \
    --schematic-url https://github.com/<user>/<repo>/blob/<40-sha>/<path/to/top_cell.sch.json>
  ```

## 2. Top-Level JSON Schema (`DbLoadPayload` + Embedded `pdkStyle`)

```json
{
  "topLibName": "openpdk_mock180",
  "topCellName": "opamp_top",
  "topViewName": "schematic",
  "layerIds": {
    "228/20": { "layerId": 228, "purposeId": 20 },
    "229/20": { "layerId": 229, "purposeId": 20 },
    "230/20": { "layerId": 230, "purposeId": 20 },
    "231/20": { "layerId": 231, "purposeId": 20 },
    "232/20": { "layerId": 232, "purposeId": 20 },
    "233/20": { "layerId": 233, "purposeId": 20 },
    "234/20": { "layerId": 234, "purposeId": 20 },
    "235/20": { "layerId": 235, "purposeId": 20 },
    "236/20": { "layerId": 236, "purposeId": 20 },
    "237/20": { "layerId": 237, "purposeId": 20 },
    "238/20": { "layerId": 238, "purposeId": 20 },
    "239/20": { "layerId": 239, "purposeId": 20 }
  },
  "pdkStyle": {
    "schema": "chip-viewer.pdk-style/1",
    "name": "OpenIC Virtuoso Schematic",
    "stipples": {
      "solid": [[1,1,1,1],[1,1,1,1],[1,1,1,1],[1,1,1,1]],
      "blockTint": [[1,0,0,0],[0,0,0,0],[0,0,1,0],[0,0,0,0]]
    },
    "layers": [
      { "layer": "wire",       "purpose": "drawing", "layerId": 228, "purposeId": 20, "fillColor": [56,214,255],  "outlineColor": [88,230,255],  "fillStyle": "outlineStipple", "stipple": "solid",     "lineWidth": 1.8, "linePattern": [1] },
      { "layer": "pin",        "purpose": "drawing", "layerId": 229, "purposeId": 20, "fillColor": [255,96,96],   "outlineColor": [255,120,120], "fillStyle": "solid",                               "lineWidth": 1.4, "linePattern": [1] },
      { "layer": "symbol",     "purpose": "drawing", "layerId": 230, "purposeId": 20, "fillColor": [255,92,92],   "outlineColor": [255,116,116], "fillStyle": "outline",                             "lineWidth": 1.5, "linePattern": [1] },
      { "layer": "device",     "purpose": "drawing", "layerId": 231, "purposeId": 20, "fillColor": [62,235,146],  "outlineColor": [82,248,166],  "fillStyle": "outlineStipple", "stipple": "solid",     "lineWidth": 1.8, "linePattern": [1] },
      { "layer": "label",      "purpose": "drawing", "layerId": 232, "purposeId": 20, "fillColor": [244,248,255], "outlineColor": [255,255,255], "fillStyle": "solid",                               "lineWidth": 1.2, "linePattern": [1] },
      { "layer": "supply",     "purpose": "drawing", "layerId": 233, "purposeId": 20, "fillColor": [255,212,72],  "outlineColor": [255,226,112], "fillStyle": "outlineStipple", "stipple": "solid",     "lineWidth": 1.7, "linePattern": [1] },
      { "layer": "param",      "purpose": "drawing", "layerId": 234, "purposeId": 20, "fillColor": [172,216,255], "outlineColor": [196,228,255], "fillStyle": "solid",                               "lineWidth": 1.1, "linePattern": [1] },
      { "layer": "frame",      "purpose": "drawing", "layerId": 235, "purposeId": 20, "fillColor": [74,96,124],   "outlineColor": [96,124,158],  "fillStyle": "outline",                             "lineWidth": 1.0, "linePattern": [1] },
      { "layer": "deviceFill", "purpose": "drawing", "layerId": 236, "purposeId": 20, "fillColor": [62,235,146],  "outlineColor": [82,248,166],  "fillStyle": "solid",                               "lineWidth": 1.4, "linePattern": [1] },
      { "layer": "junction",   "purpose": "drawing", "layerId": 237, "purposeId": 20, "fillColor": [82,232,255],  "outlineColor": [110,242,255], "fillStyle": "solid",                               "lineWidth": 1.4, "linePattern": [1] },
      { "layer": "blockBody",  "purpose": "drawing", "layerId": 238, "purposeId": 20, "fillColor": [30,62,108],   "outlineColor": [92,178,255],  "fillStyle": "outlineStipple", "stipple": "blockTint", "lineWidth": 1.6, "linePattern": [1] },
      { "layer": "sectionBox", "purpose": "drawing", "layerId": 239, "purposeId": 20, "fillColor": [42,60,84],    "outlineColor": [74,104,142],  "fillStyle": "outline",                             "lineWidth": 1.0, "linePattern": [1,1,0,0] }
    ]
  },
  "cells": [
    {
      "libName": "openpdk_mock180",
      "name": "opamp_top",
      "viewName": "schematic",
      "viewType": "schematic",
      "instances": [],
      "terminals": [],
      "shapes": {
        "rects":    [{ "objType": 2, "layer": "229/20", "bBox": [0, 0, 0.3, 0.3], "node": null }],
        "polygons": [{ "objType": 4, "layer": "236/20", "points": [[0,0],[1,0.5],[0,1]], "node": null }],
        "paths":    [{ "objType": 5, "layer": "228/20", "points": [[0,0],[10,0]], "width": 0.12, "endType": "truncateExtend", "beginExt": 0, "endExt": 0 }],
        "labels":   [{ "objType": 6, "layer": "232/20", "theLabel": "VIN", "xy": [0, 1], "height": 0.85, "justify": "centerLeft", "orient": "R0", "font": "stick" }]
      },
      "props": {
        "dbuPerMicron": 100,
        "openicHitBoxes": [
          { "ref": "Xstage1", "descendCell": "diff_stage", "x1": 10, "y1": -8, "x2": 26, "y2": 8 }
        ]
      }
    }
  ]
}
```

## 3. Virtuoso Analog & Hierarchical Drawing Rules (CRITICAL for Clean Visuals)

1. **Y-up CAD coordinates**: keep `paths` stroke `width` thin (`0.10..0.15` CAD units) and `dbuPerMicron: 100`.
2. **NO standard-cell horizontal rail cages**: place compact local `VDD` (T-bar/arrow on `233/20`) and `VSS`/`GND` (triangle on `233/20`) symbols right next to source/bulk/load terminals.
3. **Authentic analog symmetry**:
   - Current mirrors face **inward** (`R0` on left, `MY` on right) with shared horizontal gate bar and diode-connection loop.
   - Differential pairs sit symmetrically across the vertical centerline with a clean Y-fork into the tail current source.
   - PMOS includes the gate inversion bubble; MOS bulk connects via a short compact hook to local source or supply symbol.
4. **Hierarchical schematics & large arrays**:
   - Put ALL subcircuits as separate entries in `cells[]` (keeping `instances: []` in each cell so ChipViewer renders the clean symbol view instead of overlaying transistor guts inside block boxes).
   - Add `props.openicHitBoxes` on parent cells so users can **double-click** any sub-block in ChipHub to drill down just like Cadence Virtuoso!
   - Fold huge homogeneous arrays (e.g. 64×/128× power switches or DAC cells) into a clean bused symbol (`Xp<0:127>`) on the top sheet while keeping the leaf cell schematic detailed.
5. **100% Geometric LVS & Zero Commercial PDK Leakage**:
   - Every netlist instance terminal must geometrically meet its net wire or explicit net flag (no floating pins, no accidental crossings/shorts, no overlapping text labels).
   - Never embed commercial foundry names (`TSMC`/`SMIC`/`UMC`/`GF12`/`GF22`), commercial device models (`nch_*_mac`), or local absolute paths (`/home/...`, `/Users/...`).
   - Always validate with `oic schematic check <file.sch.json> --netlist <netlist...>` before pushing!
"#;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SchematicCellSummary {
    pub name: String,
    pub view_type: String,
    pub rects: usize,
    pub polygons: usize,
    pub paths: usize,
    pub labels: usize,
    pub hit_boxes: usize,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SchematicCheckReport {
    pub path: String,
    pub passed: bool,
    pub top_cell: String,
    pub top_view: String,
    pub cell_count: usize,
    pub total_shapes: usize,
    pub total_hit_boxes: usize,
    pub has_embedded_pdk_style: bool,
    pub pdk_style_name: String,
    pub cells: Vec<SchematicCellSummary>,
    pub netlist_subckts: Vec<String>,
    pub missing_netlist_cells: Vec<String>,
    pub warnings: Vec<String>,
    pub errors: Vec<String>,
}

/// Parses `.subckt <name>` (SPICE) and `subckt <name>` (Spectre) declarations from netlist text.
pub fn parse_netlist_subckts(text: &str) -> Vec<String> {
    let re = Regex::new(r"(?i)^\s*\.?subckt\s+([A-Za-z_][A-Za-z0-9_.$:-]*)\b").unwrap();
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty()
            || trimmed.starts_with('*')
            || trimmed.starts_with("//")
            || trimmed.starts_with('#')
        {
            continue;
        }
        if let Some(cap) = re.captures(trimmed) {
            let name = cap[1].to_string();
            let key = name.to_ascii_lowercase();
            if seen.insert(key) {
                out.push(name);
            }
        }
    }
    out
}

fn check_finite_coords(v: &Value, ctx: &str, errors: &mut Vec<String>) {
    if let Some(arr) = v.as_array() {
        for item in arr {
            if let Some(n) = item.as_f64() {
                if !n.is_finite() {
                    errors.push(format!("{ctx}: non-finite coordinate"));
                    return;
                }
            } else if let Some(pair) = item.as_array() {
                for coord in pair {
                    if !coord.as_f64().is_some_and(f64::is_finite) {
                        errors.push(format!("{ctx}: invalid [x,y] coordinate pair"));
                        return;
                    }
                }
            }
        }
    }
}

pub fn check_schematic_json(
    path: &Path,
    netlists: &[PathBuf],
) -> Result<(SchematicCheckReport, Vec<Violation>), OicError> {
    if path.is_symlink() || !path.is_file() {
        return Err(OicError::General(format!(
            "Schematic JSON must be a regular file (no symlinks): {}",
            path.display()
        )));
    }
    let meta = fs::metadata(path)
        .map_err(|e| OicError::General(format!("stat {}: {e}", path.display())))?;
    if meta.len() == 0 || meta.len() > MAX_SCHEMATIC_JSON_BYTES {
        return Err(OicError::General(format!(
            "Schematic JSON size must be 1 B..32 MiB (got {} bytes)",
            meta.len()
        )));
    }

    let raw_bytes = fs::read(path)
        .map_err(|e| OicError::General(format!("read {}: {e}", path.display())))?;
    if raw_bytes.len() >= 2 && raw_bytes[0] == 0x1f && raw_bytes[1] == 0x8b {
        return Err(OicError::General(
            "Gzip-compressed .sch.json.gz detected; decompress locally before running `oic schematic check` (or check the plain .sch.json before gzipping)."
                .into(),
        ));
    }
    let raw_text = String::from_utf8(raw_bytes)
        .map_err(|_| OicError::General("Schematic JSON must be valid UTF-8".into()))?;

    let violations = redact::scan_open_pdk_text(&path.display().to_string(), &raw_text);

    let root: Value = serde_json::from_str(raw_text.trim_start_matches('\u{feff}'))
        .map_err(|e| OicError::General(format!("Invalid JSON in {}: {e}", path.display())))?;
    let obj = root
        .as_object()
        .ok_or_else(|| OicError::General("Schematic JSON root must be a JSON object".into()))?;

    let mut errors = Vec::new();
    let mut warnings = Vec::new();

    let cells_val = obj
        .get("cells")
        .and_then(Value::as_array)
        .ok_or_else(|| OicError::General("Missing required `cells` array (expected TedBrain DbLoadPayload)".into()))?;
    if cells_val.is_empty() {
        errors.push("`cells` array must contain at least 1 cell".into());
    }

    let top_cell = obj
        .get("topCellName")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let top_view = obj
        .get("topViewName")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    if top_cell.is_empty() {
        warnings.push("`topCellName` is omitted; ChipViewer will default to the first cell.".into());
    }
    if !top_view.eq_ignore_ascii_case("schematic") {
        warnings.push(format!(
            "`topViewName` is {:?} (recommended: \"schematic\" so ChipHub auto-applies schematic mode).",
            top_view
        ));
    }

    let mut cell_names = BTreeSet::new();
    let mut cell_summaries = Vec::new();
    let mut total_shapes = 0usize;
    let mut total_hit_boxes = 0usize;
    let mut pending_hitboxes: Vec<(String, String, String)> = Vec::new();

    for (idx, c) in cells_val.iter().enumerate() {
        let Some(cobj) = c.as_object() else {
            errors.push(format!("cells[{idx}] must be an object"));
            continue;
        };
        let cname = cobj
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        if cname.is_empty() {
            errors.push(format!("cells[{idx}].name must be a non-empty string"));
            continue;
        }
        if !cell_names.insert(cname.clone()) {
            errors.push(format!("Duplicate cell name {:?} in cells[]", cname));
        }
        let view_type = cobj
            .get("viewType")
            .and_then(Value::as_str)
            .or_else(|| cobj.get("viewName").and_then(Value::as_str))
            .unwrap_or("")
            .to_string();
        if !view_type.eq_ignore_ascii_case("schematic") {
            warnings.push(format!(
                "cell {:?} has viewType/viewName {:?} (expected \"schematic\")",
                cname, view_type
            ));
        }

        let shapes = cobj.get("shapes").and_then(Value::as_object);
        let rects = shapes
            .and_then(|s| s.get("rects"))
            .and_then(Value::as_array)
            .map(Vec::len)
            .unwrap_or(0);
        let polygons = shapes
            .and_then(|s| s.get("polygons"))
            .and_then(Value::as_array)
            .map(Vec::len)
            .unwrap_or(0);
        let paths = shapes
            .and_then(|s| s.get("paths"))
            .and_then(Value::as_array)
            .map(Vec::len)
            .unwrap_or(0);
        let labels = shapes
            .and_then(|s| s.get("labels"))
            .and_then(Value::as_array)
            .map(Vec::len)
            .unwrap_or(0);

        if let Some(s) = shapes {
            if let Some(arr) = s.get("rects").and_then(Value::as_array) {
                for (si, r) in arr.iter().take(256).enumerate() {
                    if let Some(bb) = r.get("bBox") {
                        check_finite_coords(bb, &format!("{cname}.rects[{si}].bBox"), &mut errors);
                    } else {
                        errors.push(format!("{cname}.rects[{si}] missing bBox"));
                        break;
                    }
                }
            }
            if let Some(arr) = s.get("paths").and_then(Value::as_array) {
                for (si, p) in arr.iter().take(256).enumerate() {
                    if let Some(pts) = p.get("points") {
                        check_finite_coords(pts, &format!("{cname}.paths[{si}].points"), &mut errors);
                    } else {
                        errors.push(format!("{cname}.paths[{si}] missing points"));
                        break;
                    }
                }
            }
        }

        let cell_shape_total = rects + polygons + paths + labels;
        if cell_shape_total == 0 {
            errors.push(format!("cell {:?} has zero visible shapes", cname));
        }
        total_shapes += cell_shape_total;

        let mut hb_count = 0usize;
        if let Some(hbs) = cobj
            .get("props")
            .and_then(Value::as_object)
            .and_then(|p| p.get("openicHitBoxes"))
            .and_then(Value::as_array)
        {
            for (hi, hb) in hbs.iter().enumerate() {
                let Some(hobj) = hb.as_object() else {
                    errors.push(format!("{cname}.props.openicHitBoxes[{hi}] must be an object"));
                    continue;
                };
                let href = hobj.get("ref").and_then(Value::as_str).unwrap_or("").trim();
                let desc = hobj.get("descendCell").and_then(Value::as_str).unwrap_or("").trim();
                let coords_ok = ["x1", "y1", "x2", "y2"]
                    .iter()
                    .all(|k| hobj.get(*k).and_then(Value::as_f64).is_some_and(f64::is_finite));
                if href.is_empty() || desc.is_empty() || !coords_ok {
                    errors.push(format!(
                        "{cname}.props.openicHitBoxes[{hi}] requires ref, descendCell, and finite x1/y1/x2/y2"
                    ));
                    continue;
                }
                pending_hitboxes.push((cname.clone(), href.to_string(), desc.to_string()));
                hb_count += 1;
            }
        }
        total_hit_boxes += hb_count;

        cell_summaries.push(SchematicCellSummary {
            name: cname,
            view_type,
            rects,
            polygons,
            paths,
            labels,
            hit_boxes: hb_count,
        });
    }

    if !top_cell.is_empty() && !cell_names.contains(&top_cell) {
        errors.push(format!("`topCellName` {:?} is not present in cells[]", top_cell));
    }
    for (parent, href, target) in pending_hitboxes {
        if !cell_names.contains(&target) {
            errors.push(format!(
                "cell {:?} openicHitBox {:?} targets missing descendCell {:?}",
                parent, href, target
            ));
        }
    }

    // Validate optional embedded pdkStyle
    let mut has_embedded_pdk_style = false;
    let mut pdk_style_name = String::new();
    if let Some(ps) = obj.get("pdkStyle") {
        let Some(pobj) = ps.as_object() else {
            errors.push("`pdkStyle` must be an object".into());
            return Ok((
                SchematicCheckReport {
                    path: path.display().to_string(),
                    passed: false,
                    top_cell,
                    top_view,
                    cell_count: cell_summaries.len(),
                    total_shapes,
                    total_hit_boxes,
                    has_embedded_pdk_style: false,
                    pdk_style_name,
                    cells: cell_summaries,
                    netlist_subckts: Vec::new(),
                    missing_netlist_cells: Vec::new(),
                    warnings,
                    errors,
                },
                violations,
            ));
        };
        let schema = pobj.get("schema").and_then(Value::as_str).unwrap_or("");
        if schema != "chip-viewer.pdk-style/1" {
            errors.push(format!(
                "`pdkStyle.schema` must be \"chip-viewer.pdk-style/1\" (got {:?})",
                schema
            ));
        }
        pdk_style_name = pobj
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("Embedded PDK Style")
            .to_string();
        let stipples = pobj
            .get("stipples")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        if let Some(layers) = pobj.get("layers").and_then(Value::as_array) {
            if layers.is_empty() {
                errors.push("`pdkStyle.layers` must be non-empty".into());
            } else {
                has_embedded_pdk_style = schema == "chip-viewer.pdk-style/1";
                for (li, layer) in layers.iter().enumerate() {
                    let Some(lobj) = layer.as_object() else {
                        errors.push(format!("pdkStyle.layers[{li}] must be an object"));
                        continue;
                    };
                    if lobj.get("layerId").and_then(Value::as_i64).is_none()
                        || lobj.get("purposeId").and_then(Value::as_i64).is_none()
                    {
                        errors.push(format!("pdkStyle.layers[{li}] missing integer layerId/purposeId"));
                    }
                    for ck in ["fillColor", "outlineColor"] {
                        let ok = lobj
                            .get(ck)
                            .and_then(Value::as_array)
                            .is_some_and(|a| {
                                a.len() == 3
                                    && a.iter()
                                        .all(|n| n.as_u64().is_some_and(|v| v <= 255))
                            });
                        if !ok {
                            errors.push(format!("pdkStyle.layers[{li}].{ck} must be [0..255, 0..255, 0..255]"));
                        }
                    }
                    if let Some(st) = lobj.get("stipple").and_then(Value::as_str) {
                        if !stipples.contains_key(st) {
                            errors.push(format!(
                                "pdkStyle.layers[{li}] references undefined stipple {:?}",
                                st
                            ));
                        }
                    }
                }
            }
        } else {
            errors.push("`pdkStyle.layers` array is required".into());
        }
    }

    // Cross-check optional SPICE/Spectre netlists
    let mut netlist_subckts = Vec::new();
    let mut seen_sub = BTreeMap::new();
    for nl_path in netlists {
        let nl_text = fs::read_to_string(nl_path)
            .map_err(|e| OicError::General(format!("read netlist {}: {e}", nl_path.display())))?;
        for sub in parse_netlist_subckts(&nl_text) {
            let k = sub.to_ascii_lowercase();
            if seen_sub.insert(k, true).is_none() {
                netlist_subckts.push(sub);
            }
        }
    }
    let lower_cells: BTreeSet<String> = cell_names.iter().map(|s| s.to_ascii_lowercase()).collect();
    let missing_netlist_cells: Vec<String> = netlist_subckts
        .iter()
        .filter(|s| !lower_cells.contains(&s.to_ascii_lowercase()))
        .cloned()
        .collect();
    if !missing_netlist_cells.is_empty() {
        warnings.push(format!(
            "Netlist subcircuits not present in schematic cells[]: {}",
            missing_netlist_cells.join(", ")
        ));
    }

    let passed = errors.is_empty() && violations.is_empty();
    Ok((
        SchematicCheckReport {
            path: path.display().to_string(),
            passed,
            top_cell,
            top_view,
            cell_count: cell_summaries.len(),
            total_shapes,
            total_hit_boxes,
            has_embedded_pdk_style,
            pdk_style_name,
            cells: cell_summaries,
            netlist_subckts,
            missing_netlist_cells,
            warnings,
            errors,
        },
        violations,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_spectre_and_spice_subckts() {
        let text = "* comment\nsubckt hldo_mos vin vout vss\nends\n.SUBCKT opamp_core vip vin out\n.ends\n";
        assert_eq!(parse_netlist_subckts(text), vec!["hldo_mos", "opamp_core"]);
    }

    #[test]
    fn validates_schematic_json_and_blocks_commercial_pdk_leaks() {
        let tmp = std::env::temp_dir().join(format!("oic-sch-test-{}", std::process::id()));
        fs::create_dir_all(&tmp).unwrap();
        let sch_path = tmp.join("top.sch.json");
        let nl_path = tmp.join("top.scs");
        fs::write(&nl_path, "subckt top in out\nends\nsubckt leaf a b\nends\n").unwrap();

        let good = json!({
            "topLibName": "mock180",
            "topCellName": "top",
            "topViewName": "schematic",
            "pdkStyle": {
                "schema": "chip-viewer.pdk-style/1",
                "name": "OpenPDK Virtuoso",
                "stipples": { "solid": [[1,1],[1,1]] },
                "layers": [{
                    "layer": "wire", "purpose": "drawing", "layerId": 228, "purposeId": 20,
                    "fillColor": [56, 214, 255], "outlineColor": [88, 230, 255],
                    "fillStyle": "outlineStipple", "stipple": "solid", "lineWidth": 1.8, "linePattern": [1]
                }]
            },
            "cells": [
                {
                    "libName": "mock180", "name": "top", "viewName": "schematic", "viewType": "schematic",
                    "instances": [], "terminals": [],
                    "shapes": {
                        "rects": [], "polygons": [],
                        "paths": [{ "objType": 5, "layer": "228/20", "points": [[0,0],[10,0]], "width": 0.12 }],
                        "labels": [{ "objType": 6, "layer": "232/20", "theLabel": "IN", "xy": [0, 1], "height": 0.8 }]
                    },
                    "props": {
                        "dbuPerMicron": 100,
                        "openicHitBoxes": [{ "ref": "X1", "descendCell": "leaf", "x1": 1, "y1": 1, "x2": 5, "y2": 5 }]
                    }
                },
                {
                    "libName": "mock180", "name": "leaf", "viewName": "schematic", "viewType": "schematic",
                    "instances": [], "terminals": [],
                    "shapes": {
                        "rects": [{ "objType": 2, "layer": "229/20", "bBox": [0,0,1,1] }],
                        "polygons": [], "paths": [], "labels": []
                    },
                    "props": { "dbuPerMicron": 100 }
                }
            ]
        });
        fs::write(&sch_path, serde_json::to_string(&good).unwrap()).unwrap();
        let (rep, viols) = check_schematic_json(&sch_path, &[nl_path.clone()]).unwrap();
        assert!(rep.passed, "expected pass, errors={:?}", rep.errors);
        assert!(viols.is_empty());
        assert_eq!(rep.cell_count, 2);
        assert_eq!(rep.total_hit_boxes, 1);
        assert!(rep.missing_netlist_cells.is_empty());

        // Inject commercial PDK leak -> must be caught in violations
        let bad_str = serde_json::to_string(&good).unwrap().replace("mock180", "tsmc28hpc");
        fs::write(&sch_path, bad_str).unwrap();
        let (rep2, viols2) = check_schematic_json(&sch_path, &[nl_path]).unwrap();
        assert!(!rep2.passed);
        assert!(viols2.iter().any(|v| v.rule == "FOUNDRY_NDA_IDENTIFIER"));

        let _ = fs::remove_dir_all(&tmp);
    }
}
