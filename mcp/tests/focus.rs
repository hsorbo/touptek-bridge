//! Explicitly opt-in native hardware write tests. No private USB commands.
use serde_json::Value;
use touptek_mcp::{
    backend::{Hardware, Payload},
    controls::{Change, Setting},
};

fn json(payload: Payload) -> Value {
    match payload {
        Payload::Json(v) => v,
        _ => panic!("Expected JSON"),
    }
}
struct Restore<'a> {
    hardware: &'a mut Hardware,
    device: String,
    original: i64,
}
impl Drop for Restore<'_> {
    fn drop(&mut self) {
        self.hardware
            .set_controls(
                Some(&self.device),
                &[Change {
                    setting: Setting::Focus,
                    value: self.original,
                }],
            )
            .expect("Restore original focus");
    }
}

#[test]
#[ignore = "Explicitly authorized focus movement: one advertised step, checked readback and restoration"]
fn native_focus_step_and_selected_default_reset() {
    let _lock = Hardware::lock().unwrap();
    let mut hardware = Hardware::new(None).unwrap();
    let inventory = json(hardware.list().unwrap());
    let device = inventory["microscopes"][0]["id"]
        .as_str()
        .expect("Connect microscope")
        .to_owned();
    let before = json(hardware.get_controls(Some(&device)).unwrap());
    let focus = before["controls"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["setting"] == "focus")
        .unwrap();
    let original = focus["value"].as_i64().unwrap();
    let step = focus["step"].as_u64().unwrap() as i64;
    let max = focus["max"].as_i64().unwrap();
    let changed = if original + step <= max {
        original + step
    } else {
        original - step
    };
    let restore = Restore {
        hardware: &mut hardware,
        device,
        original,
    };
    let result = json(
        restore
            .hardware
            .set_controls(
                Some(&restore.device),
                &[Change {
                    setting: Setting::Focus,
                    value: changed,
                }],
            )
            .unwrap(),
    );
    assert_eq!(result["confirmed"][0]["value"], changed);
    if original == focus["default"].as_i64().unwrap() {
        let result = json(
            restore
                .hardware
                .reset_controls(Some(&restore.device), &[Setting::Focus])
                .unwrap(),
        );
        assert_eq!(result["confirmed"][0]["value"], original);
    } else {
        restore
            .hardware
            .set_controls(
                Some(&restore.device),
                &[Change {
                    setting: Setting::Focus,
                    value: original,
                }],
            )
            .unwrap();
    }
    assert_eq!(
        json(
            restore
                .hardware
                .get_controls(Some(&restore.device))
                .unwrap()
        ),
        before
    );
    eprintln!("Native focus step: {original} -> {changed} -> {original}; original restored");
}
