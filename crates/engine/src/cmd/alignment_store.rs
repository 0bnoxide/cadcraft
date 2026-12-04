//! Standard entity extension dictionaries keep exact route definitions with their carrier.
use crate::Result;
use cadcraft_alignment::{Alignment, Kind, MAX_ELEMENTS, ValidatedAlignment};
use cadcraft_doc::foreign::ForeignObject;
use cadcraft_doc::{Drawing, Handle, RawTag};
use cadcraft_doc::{EntityKind, LwPolyline};
use cadcraft_geom::{Mat3, PolyVertex, Vec2, Vec3};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Stored {
    pub version: u32,
    pub definition: Alignment,
    pub chord_tolerance: f64,
    #[serde(default)]
    pub profiles: cadcraft_alignment::profile::Profiles,
}
pub(super) fn carrier(data: &Stored) -> Result<LwPolyline> {
    let view = data.definition.validated().map_err(|e| super::bad("alignment", e.to_string()))?;
    carrier_from_view(&view, data.chord_tolerance)
}
fn carrier_from_view(view: &ValidatedAlignment<'_>, tolerance: f64) -> Result<LwPolyline> {
    let vertices = view
        .carrier_vertices(tolerance)
        .map_err(|e| super::bad("alignment", e.to_string()))?
        .into_iter()
        .map(|v| PolyVertex::with_bulge(Vec2::new(v.point[0], v.point[1]), v.bulge))
        .collect();
    Ok(LwPolyline { vertices, closed: false, const_width: 0., elevation: 0., plinegen: false })
}
pub(super) fn load(d: &Drawing, handle: Handle) -> Result<Stored> {
    let data = load_data(d, handle)?;
    validated(d, handle, &data)?;
    Ok(data)
}
pub(super) fn load_data(d: &Drawing, handle: Handle) -> Result<Stored> {
    let raw = read_data(d, handle)?;
    let value: serde_json::Value = serde_json::from_str(&raw).map_err(|_| invalid("malformed JSON"))?;
    if value.get("definition").and_then(|v| v.get("elements")).and_then(|v| v.as_array()).is_none_or(|v| v.len() > MAX_ELEMENTS) {
        return Err(invalid("element count limit"));
    }
    if let Some(profiles) = value.get("profiles") {
        if profiles.get("design").and_then(|d| d.get("pvis")).and_then(|v| v.as_array()).is_some_and(|p| p.len() > MAX_ELEMENTS) {
            return Err(invalid("too many PVIs"));
        }
        if let Some(segments) = profiles.get("ground").and_then(|g| g.get("segments")).and_then(|v| v.as_array()) {
            let total = segments.iter().try_fold(0usize, |n, v| n.checked_add(v.as_array().map_or(0, Vec::len)));
            if segments.len() > cadcraft_alignment::MAX_POINTS || total.is_none_or(|n| n > cadcraft_alignment::MAX_POINTS) {
                return Err(invalid("too many ground samples"));
            }
        }
    }
    let data: Stored = serde_json::from_value(value).map_err(|_| invalid("invalid definition fields"))?;
    if data.version != 1 {
        return Err(invalid("unsupported storage version"));
    }
    Ok(data)
}
pub(super) fn validated<'a>(d: &Drawing, handle: Handle, data: &'a Stored) -> Result<ValidatedAlignment<'a>> {
    let view = data.definition.validated().map_err(|e| invalid(&e.to_string()))?;
    data.profiles.validate_on(&view).map_err(|e| invalid(&e.to_string()))?;
    let expected = carrier_from_view(&view, data.chord_tolerance)?;
    let e = d.entity(handle).ok_or_else(|| invalid("carrier missing"))?;
    let EntityKind::LwPolyline(actual) = &e.kind else { return Err(invalid("carrier is not a lightweight polyline")) };
    let equal = actual.vertices.len() == expected.vertices.len()
        && !actual.closed
        && actual.elevation == 0.
        && actual.const_width == 0.
        && e.common.extrusion == Vec3::Z
        && actual.vertices.iter().zip(&expected.vertices).all(|(a, b)| {
            (a.bulge - b.bulge).abs() <= 1e-9
                && a.start_width == 0.
                && a.end_width == 0.
                && (a.p.x - b.p.x).abs() <= 1e-7
                && (a.p.y - b.p.y).abs() <= 1e-7
        });
    if !equal {
        return Err(super::bad("alignment", "STALE_ALIGNMENT: carrier geometry differs from its exact definition"));
    }
    Ok(view)
}
/// Apply a planar similarity to the exact definition while keeping the station origin fixed.
pub(super) fn transformed(d: &Drawing, handle: Handle, matrix: &Mat3, height_scale: Option<(f64, f64)>, copy: bool) -> Result<(Stored, bool)> {
    let mut data = load(d, handle)?;
    let Some(scale) = matrix.similarity_scale().filter(|scale| scale.is_finite() && !matrix.is_mirroring()) else {
        return Err(super::bad("alignment", "only planar translation, rotation and positive uniform scale are supported"));
    };
    let scale = if let Some((base_z, factor)) = height_scale {
        if base_z != 0. && factor != 1. {
            return Err(super::bad("alignment", "scale must keep the alignment in the XY plane"));
        }
        factor
    } else if (scale - 1.).abs() <= 4. * f64::EPSILON {
        // The length of a rotation matrix column can differ from one by roundoff.
        1.
    } else {
        scale
    };
    if scale != 1. && data.profiles.design.is_some() {
        return Err(super::bad("alignment", "cannot scale an alignment with a design profile"));
    }
    if *matrix == Mat3::IDENTITY && !copy {
        return Ok((data, false));
    }
    let angle = matrix.b.atan2(matrix.a);
    let mut changed = false;
    for element in &mut data.definition.elements {
        let before = element.clone();
        let [x, y] = element.start;
        let point = matrix.apply(Vec2::new(x, y));
        element.start = [point.x, point.y];
        if angle != 0. {
            element.direction = (element.direction.rem_euclid(std::f64::consts::TAU) + angle).rem_euclid(std::f64::consts::TAU);
        }
        element.length *= scale;
        match &mut element.kind {
            Kind::Line => {}
            Kind::Arc { radius, .. } => *radius *= scale,
            Kind::Spiral { radius_start, radius_end, .. } => {
                *radius_start = radius_start.map(|r| r * scale);
                *radius_end = radius_end.map(|r| r * scale);
            }
        }
        changed |= *element != before;
    }
    if changed || copy {
        data.chord_tolerance *= scale;
        // Ground samples belong to the source placement, and copied routes must resample.
        data.profiles.ground = None;
    }
    Ok((data, changed))
}
pub(super) fn save(d: &mut Drawing, handle: Handle, data: &Stored) -> Result<()> {
    save_in(d, &mut RecordIndex::new(d), handle, data)
}
pub(super) fn save_in(d: &mut Drawing, index: &mut RecordIndex, handle: Handle, data: &Stored) -> Result<()> {
    data.profiles.validate(&data.definition).map_err(|e| invalid(&e.to_string()))?;
    save_record_in(d, index, handle, KEY, data)
}
pub(super) fn save_record(d: &mut Drawing, handle: Handle, key: &str, data: &impl Serialize) -> Result<()> {
    save_record_in(d, &mut RecordIndex::new(d), handle, key, data)
}
/// [`save_record`] for a command that writes many records: `index` is built once for the
/// command, so each record costs no scan of every drawing object (#92).
pub(super) fn save_record_in(d: &mut Drawing, index: &mut RecordIndex, handle: Handle, key: &str, data: &impl Serialize) -> Result<()> {
    // Serialization is capped while writing, before an input-sized string can be allocated.
    struct Capped(Vec<u8>);
    impl std::io::Write for Capped {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            if self.0.len().saturating_add(b.len()) > MAX_DATA {
                return Err(std::io::Error::other("alignment data exceeds 8MiB"));
            }
            self.0.extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut buf = Capped(Vec::new());
    serde_json::to_writer(&mut buf, data).map_err(|_| invalid("data exceeds 8MiB or cannot be serialized"))?;
    let utf8 = String::from_utf8(buf.0).map_err(|_| invalid("invalid JSON encoding"))?;
    let mut ascii = String::new();
    for c in utf8.chars() {
        if ascii.len().saturating_add(12) > MAX_DATA {
            return Err(invalid("ASCII JSON exceeds 8MiB"));
        }
        if c.is_ascii() {
            ascii.push(c)
        } else {
            let mut units = [0; 2];
            for u in c.encode_utf16(&mut units) {
                use std::fmt::Write;
                write!(&mut ascii, "\\u{u:04x}").map_err(|_| invalid("encoding failed"))?;
            }
        }
    }
    write_record_in(d, index, handle, key, &ascii)
}

/// Where each kept drawing object is, by handle, and the largest object handle. A command that
/// writes many records builds it once, so the records cost work linear in their number rather than
/// a scan of every object per record (#92). The index checks the object list on every use and is
/// rebuilt when anything else changed the list.
pub(super) struct RecordIndex {
    at: HashMap<Handle, usize>,
    maximum: u64,
    len: usize,
    last: Option<Handle>,
    /// Objects visited while building, so tests can bound the work.
    scanned: usize,
}
impl RecordIndex {
    pub(super) fn new(d: &Drawing) -> Self {
        let mut index = RecordIndex { at: HashMap::new(), maximum: 0, len: 0, last: None, scanned: 0 };
        index.rebuild(d);
        index
    }
    fn rebuild(&mut self, d: &Drawing) {
        let objects = &d.foreign.objects;
        self.at.clear();
        self.maximum = 0;
        for (position, o) in objects.iter().enumerate() {
            // The first object with a handle wins, as a linear search would find it.
            self.at.entry(o.handle).or_insert(position);
            self.maximum = self.maximum.max(o.handle.0);
        }
        self.len = objects.len();
        self.last = objects.last().map(|o| o.handle);
        self.scanned = self.scanned.saturating_add(objects.len());
    }
    fn refresh(&mut self, d: &Drawing) {
        if self.len != d.foreign.objects.len() || self.last != d.foreign.objects.last().map(|o| o.handle) {
            self.rebuild(d);
        }
    }
    /// The position of the object `handle` of type `kind`.
    fn find(&mut self, d: &Drawing, handle: Handle, kind: &str) -> Option<usize> {
        self.refresh(d);
        let hit = |index: &Self| index.at.get(&handle).copied().filter(|&i| d.foreign.objects.get(i).is_some_and(|o| o.handle == handle));
        // A miss rebuilds once: something may have changed the list without changing its length
        // or last object. A miss is an error for every caller, so this costs nothing on success.
        let position = match hit(self) {
            Some(position) => position,
            None => {
                self.rebuild(d);
                hit(self)?
            }
        };
        d.foreign.objects.get(position).is_some_and(|o| o.kind == kind).then_some(position)
    }
    /// Note the `count` objects just pushed onto the end of the list.
    fn rebuild_tail(&mut self, d: &Drawing, count: usize) {
        let objects = &d.foreign.objects;
        if self.len.saturating_add(count) != objects.len() {
            self.rebuild(d);
            return;
        }
        for (position, o) in objects.iter().enumerate().skip(self.len) {
            self.at.entry(o.handle).or_insert(position);
            self.maximum = self.maximum.max(o.handle.0);
        }
        self.len = objects.len();
        self.last = objects.last().map(|o| o.handle);
    }
    #[cfg(test)]
    pub(super) fn scanned(&self) -> usize {
        self.scanned
    }
}

const KEY: &str = "CADCRAFT_ALIGNMENT";
const MAX_DATA: usize = 8 * 1024 * 1024;
fn tag(code: i32, value: impl ToString) -> RawTag {
    RawTag { code, value: value.to_string() }
}
fn invalid(reason: &str) -> crate::EngineError {
    super::bad("alignment", format!("INVALID_ALIGNMENT_DATA: {reason}"))
}
/// Detect alignment records among transform targets without scanning all objects for each entity.
pub(super) fn is_carrier(d: &Drawing, handle: Handle, index: &mut Option<RecordIndex>) -> Result<bool> {
    let Some(dict) = d.foreign.entities.get(&handle).and_then(|x| x.xdict) else { return Ok(false) };
    let index = index.get_or_insert_with(|| RecordIndex::new(d));
    let Some(object) = index.at.get(&dict).and_then(|&at| d.foreign.objects.get(at)).filter(|o| o.kind == "DICTIONARY") else { return Ok(false) };
    Ok(dictionary_entry(object, KEY)?.is_some())
}
pub(super) fn record_handle_for(d: &Drawing, handle: Handle, name: &str) -> Result<Option<Handle>> {
    let Some(dict) = d.foreign.entities.get(&handle).and_then(|x| x.xdict) else { return Ok(None) };
    let dict =
        d.foreign.objects.iter().find(|o| o.handle == dict && o.kind == "DICTIONARY").ok_or_else(|| invalid("missing extension dictionary"))?;
    dictionary_entry(dict, name)
}
/// The handle the extension dictionary `dict` stores under `name`.
fn dictionary_entry(dict: &ForeignObject, name: &str) -> Result<Option<Handle>> {
    let mut out = None;
    for (index, key) in dict.tags.iter().enumerate() {
        if key.code == 3 && key.value == name {
            let value = dict.tags.get(index + 1).ok_or_else(|| invalid("duplicate or malformed alignment entry"))?;
            if out.is_some() || !matches!(value.code, 350 | 360) {
                return Err(invalid("duplicate or malformed alignment entry"));
            }
            out = Some(Handle::parse_hex(&value.value).ok_or_else(|| invalid("invalid XRECORD handle"))?);
        }
    }
    Ok(out)
}
#[cfg(test)]
fn write_data(d: &mut Drawing, handle: Handle, data: &str) -> Result<()> {
    write_record_in(d, &mut RecordIndex::new(d), handle, KEY, data)
}
fn write_record_in(d: &mut Drawing, index: &mut RecordIndex, handle: Handle, key: &str, data: &str) -> Result<()> {
    if data.is_empty() || data.len() > MAX_DATA || !data.is_ascii() {
        return Err(invalid("ASCII JSON payload exceeds 8MiB or is empty"));
    }
    if d.entity(handle).is_none() {
        return Err(invalid("carrier does not exist"));
    }
    let old_dict = d.foreign.entities.get(&handle).and_then(|x| x.xdict);
    let dict_at = match old_dict {
        Some(dict) => Some(index.find(d, dict, "DICTIONARY").ok_or_else(|| invalid("missing extension dictionary"))?),
        None => None,
    };
    let existing = match dict_at {
        Some(at) => dictionary_entry(&d.foreign.objects[at], key)?,
        None => None,
    };
    if let Some(record) = existing {
        let at = index.find(d, record, "XRECORD").ok_or_else(|| invalid("missing alignment XRECORD"))?;
        let f = Arc::make_mut(&mut d.foreign);
        let obj = f.objects.get_mut(at).ok_or_else(|| invalid("missing alignment XRECORD"))?;
        obj.tags.retain(|t| t.code != 1);
        obj.tags.extend(data.as_bytes().chunks(240).map(|b| tag(1, String::from_utf8_lossy(b))));
        return Ok(());
    }
    index.refresh(d);
    let next = d.handseed.max(index.maximum.saturating_add(1));
    if next > u64::MAX - 3 {
        return Err(invalid("handle space exhausted"));
    }
    d.handseed = next;
    let dict = old_dict.unwrap_or_else(|| d.new_handle());
    let record = d.new_handle();
    let f = Arc::make_mut(&mut d.foreign);
    let dict_at = match dict_at {
        Some(at) => at,
        None => {
            f.objects.push(ForeignObject {
                handle: dict,
                kind: "DICTIONARY".into(),
                tags: vec![tag(5, dict.hex()), tag(330, handle.hex()), tag(100, "AcDbDictionary"), tag(280, 1), tag(281, 1)],
            });
            f.entities.entry(handle).or_default().xdict = Some(dict);
            f.objects.len() - 1
        }
    };
    let object = f.objects.get_mut(dict_at).ok_or_else(|| invalid("missing extension dictionary"))?;
    object.tags.extend([tag(3, key), tag(360, record.hex())]);
    let mut tags = vec![tag(5, record.hex()), tag(330, dict.hex()), tag(100, "AcDbXrecord"), tag(280, 1)];
    tags.extend(data.as_bytes().chunks(240).map(|b| tag(1, String::from_utf8_lossy(b))));
    f.objects.push(ForeignObject { handle: record, kind: "XRECORD".into(), tags });
    // The new dictionary, if any, and the record: both at the end of the list.
    index.rebuild_tail(d, if old_dict.is_none() { 2 } else { 1 });
    Ok(())
}
fn read_data(d: &Drawing, handle: Handle) -> Result<String> {
    read_record(d, handle, KEY)
}
pub(super) fn read_record(d: &Drawing, handle: Handle, key: &str) -> Result<String> {
    let record = record_handle_for(d, handle, key)?.ok_or_else(|| invalid("object has no owned record"))?;
    let obj = d.foreign.objects.iter().find(|o| o.handle == record && o.kind == "XRECORD").ok_or_else(|| invalid("missing alignment XRECORD"))?;
    let mut data = String::new();
    for t in obj.tags.iter().filter(|t| t.code == 1) {
        if !t.value.is_ascii() || t.value.len() > 240 || data.len().saturating_add(t.value.len()) > MAX_DATA {
            return Err(invalid("invalid or oversized JSON chunk"));
        }
        data.push_str(&t.value);
    }
    if data.is_empty() {
        return Err(invalid("empty alignment data"));
    }
    Ok(data)
}

#[cfg(test)]
mod tests {
    use super::*;
    use cadcraft_doc::{Common, EntityKind, LwPolyline, Space};
    use cadcraft_geom::{PolyVertex, Vec2};

    #[test]
    fn rewrite_preserves_foreign_dictionary_entries() {
        let mut d = Drawing::new_metric();
        let h = d.add(&Space::Model, Common::default(), EntityKind::Point(cadcraft_doc::Point { p: cadcraft_geom::Vec3::ZERO, angle: 0. })).unwrap();
        write_data(&mut d, h, "{\"version\":1}").unwrap();
        let dict = d.foreign.entities.get(&h).unwrap().xdict.unwrap();
        let foreign = d.new_handle();
        let object = ForeignObject {
            handle: foreign,
            kind: "XRECORD".into(),
            tags: vec![tag(5, foreign.hex()), tag(330, dict.hex()), tag(100, "AcDbXrecord"), tag(280, 1), tag(1, "user data")],
        };
        let f = Arc::make_mut(&mut d.foreign);
        f.objects.iter_mut().find(|o| o.handle == dict).unwrap().tags.extend([tag(3, "OTHER_APP"), tag(360, foreign.hex())]);
        f.objects.push(object.clone());
        write_data(&mut d, h, "{\"version\":2}").unwrap();
        assert_eq!(d.foreign.objects.iter().find(|o| o.handle == foreign).unwrap(), &object);
        assert!(d.foreign.objects.iter().find(|o| o.handle == dict).unwrap().tags.iter().any(|t| t.code == 3 && t.value == "OTHER_APP"));
        assert_eq!(read_data(&d, h).unwrap(), "{\"version\":2}");
    }

    fn point(d: &mut Drawing) -> Handle {
        d.add(&Space::Model, Common::default(), EntityKind::Point(cadcraft_doc::Point { p: cadcraft_geom::Vec3::ZERO, angle: 0. })).unwrap()
    }

    #[test]
    fn many_records_through_one_index_cost_one_scan_of_the_objects() {
        let mut d = Drawing::new_metric();
        // Unrelated objects already in the drawing, as a large production file would have.
        for _ in 0..3000 {
            let h = d.new_handle();
            Arc::make_mut(&mut d.foreign).objects.push(ForeignObject { handle: h, kind: "XRECORD".into(), tags: vec![tag(5, h.hex())] });
        }
        let carriers: Vec<Handle> = (0..2000).map(|_| point(&mut d)).collect();
        let before = d.foreign.objects.len();
        let mut index = RecordIndex::new(&d);
        for (i, &h) in carriers.iter().enumerate() {
            save_record_in(&mut d, &mut index, h, KEY, &i).unwrap();
        }
        // A rewrite of the same records goes through the same index too.
        for (i, &h) in carriers.iter().enumerate() {
            save_record_in(&mut d, &mut index, h, KEY, &(i + 1)).unwrap();
        }
        assert_eq!(index.scanned(), before, "the objects are scanned once, not once per record");
        assert_eq!(d.foreign.objects.len(), before + 2 * carriers.len());
        for (i, &h) in carriers.iter().enumerate() {
            assert_eq!(read_data(&d, h).unwrap(), (i + 1).to_string());
        }
        let mut handles: Vec<u64> = d.foreign.objects.iter().map(|o| o.handle.0).collect();
        handles.sort_unstable();
        handles.dedup();
        assert_eq!(handles.len(), d.foreign.objects.len(), "every new object has its own handle");
    }

    #[test]
    fn an_index_follows_objects_added_outside_it() {
        let mut d = Drawing::new_metric();
        let (a, b) = (point(&mut d), point(&mut d));
        let mut index = RecordIndex::new(&d);
        save_record_in(&mut d, &mut index, a, KEY, &1).unwrap();
        // Another writer adds an object with a handle above the drawing's seed.
        let stray = Handle(d.handseed + 50);
        Arc::make_mut(&mut d.foreign).objects.push(ForeignObject { handle: stray, kind: "XRECORD".into(), tags: vec![tag(5, stray.hex())] });
        save_record_in(&mut d, &mut index, b, KEY, &2).unwrap();
        save_record_in(&mut d, &mut index, a, KEY, &3).unwrap();
        assert_eq!(read_data(&d, a).unwrap(), "3");
        assert_eq!(read_data(&d, b).unwrap(), "2");
        let record = record_handle_for(&d, b, KEY).unwrap().unwrap();
        assert!(record.0 > stray.0, "new handles stay above every existing object");
    }

    #[test]
    fn large_xrecord_survives_dxf_and_dwg_reopen() {
        cadcraft_io::dwg_worker::allow_in_process();
        let mut d = Drawing::new_metric();
        let h = d
            .add(
                &Space::Model,
                Common::default(),
                EntityKind::LwPolyline(LwPolyline {
                    vertices: vec![PolyVertex::new(Vec2::ZERO), PolyVertex::new(Vec2::new(10., 0.))],
                    closed: false,
                    const_width: 0.,
                    elevation: 0.,
                    plinegen: false,
                }),
            )
            .unwrap();
        // Exceeds the entire 16KiB xdata budget, forcing an XRECORD rather than xdata.
        let data = format!("{{\"name\":\"\\u8def\\u7ebf\",\"data\":\"{}\"}}", "0123456789".repeat(4000));
        write_data(&mut d, h, &data).unwrap();
        for file in ["alignment.dxf", "alignment.dwg"] {
            let bytes = cadcraft_io::write(&d, file).unwrap();
            let reopened = cadcraft_io::read(&bytes, file).unwrap();
            let carrier = reopened.model.iter().find(|e| matches!(e.kind, EntityKind::LwPolyline(_))).unwrap().handle;
            assert_eq!(read_data(&reopened, carrier).unwrap(), data, "{file}");
            let bytes = cadcraft_io::write(&reopened, file).unwrap();
            let twice = cadcraft_io::read(&bytes, file).unwrap();
            let carrier = twice.model.iter().find(|e| matches!(e.kind, EntityKind::LwPolyline(_))).unwrap().handle;
            assert_eq!(read_data(&twice, carrier).unwrap(), data, "second {file}");
        }
    }
}
