#!/usr/bin/env python3

"""Engine unit tests: python3 scripts/test_fast_ui.py"""

from __future__ import annotations

import contextlib
import importlib.util
import io
import itertools
import json
import plistlib
import os
import shutil
import subprocess
import sys
import tempfile
import time
import unittest
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))
import fast_ui  # noqa: E402
import fast_ui_map  # noqa: E402

# Pillow is optional for the engine (only `motion` needs it), so the suite must run without it.
HAVE_PILLOW = importlib.util.find_spec("PIL") is not None


def app_spec(tmp: Path, simulator: str) -> dict:
    src = tmp / "Sources"
    src.mkdir(exist_ok=True)
    if not (src / "A.swift").exists():
        (src / "A.swift").write_text("let a = 1\n")
    return {
        "project": str(tmp / "App.xcodeproj"),
        "scheme": "App",
        "configuration": "Debug",
        "simulator": simulator,
        "bundle_id": "com.example.app",
        "app_path": str(tmp / "App.app"),
        "derived_data": str(tmp / "dd"),
        "build_inputs": [str(src)],
    }



_LOCKS = tempfile.TemporaryDirectory()


def setUpModule() -> None:
    # main() takes a simulator lease; keep the tests' leases out of ~/Library/Caches.
    fast_ui.LOCK_DIR = Path(_LOCKS.name)
    fast_ui.APP_LOG_DIR = Path(_LOCKS.name) / "app-log"


def tearDownModule() -> None:
    _LOCKS.cleanup()

class FingerprintTests(unittest.TestCase):
    def test_fingerprint_ignores_simulator(self) -> None:
        with tempfile.TemporaryDirectory() as raw:
            tmp = Path(raw)
            first = fast_ui.build_fingerprint(app_spec(tmp, "SIM-A"), tmp)
            second = fast_ui.build_fingerprint(app_spec(tmp, "SIM-B"), tmp)
        self.assertEqual(first, second)

    def test_fingerprint_changes_with_source(self) -> None:
        with tempfile.TemporaryDirectory() as raw:
            tmp = Path(raw)
            spec = app_spec(tmp, "SIM-A")
            first = fast_ui.build_fingerprint(spec, tmp)
            (tmp / "Sources" / "A.swift").write_text("let a = 22\n")
            second = fast_ui.build_fingerprint(spec, tmp)
        self.assertNotEqual(first, second)


class HierarchyTests(unittest.TestCase):
    def test_describe_ui_retries_transient_failure(self) -> None:
        good = mock.Mock(stdout='[{"AXLabel": "Widgets", "type": "Button"}]', returncode=0)
        calls = [fast_ui.FastUIError("boom"), good]

        def fake_axe(udid, *args, check=True):
            value = calls.pop(0)
            if isinstance(value, Exception):
                raise value
            return value

        with mock.patch.object(fast_ui, "axe", side_effect=fake_axe), \
                mock.patch.object(fast_ui.time, "sleep"):
            nodes = fast_ui.hierarchy("SIM")
        self.assertEqual(nodes[0]["AXLabel"], "Widgets")

    def test_visible_labels_are_screen_ordered_deduped_and_denoised(self) -> None:
        nodes = [
            {"AXLabel": "B", "frame": {"x": 0, "y": 50}},
            {"AXLabel": "A", "frame": {"x": 0, "y": 10}},
            {"AXLabel": "B", "frame": {"x": 0, "y": 90}},
            {"AXLabel": "14:22", "frame": {"x": 0, "y": 0}},
            {"AXLabel": "100%", "frame": {"x": 0, "y": 0}},
            {"AXLabel": "", "frame": {"x": 0, "y": 0}},
            {"AXLabel": "Vertical scroll bar, 2 pages", "frame": {"x": 0, "y": 5}},
            {"AXLabel": "Horizontal scroll bar, 1 page", "frame": {"x": 0, "y": 6}},
        ]
        self.assertEqual(fast_ui.visible_labels(nodes), ["A", "B"])
        many = [{"AXLabel": f"L{i:03d}"} for i in range(100)]
        self.assertEqual(len(fast_ui.visible_labels(many, limit=12)), 12)

    def test_hierarchy_reuses_a_fresh_tree_until_a_gesture(self) -> None:
        good = mock.Mock(stdout='[{"AXLabel": "A", "type": "Button"}]', returncode=0)
        with mock.patch.object(fast_ui, "axe", return_value=good) as axe, mock.patch.object(fast_ui.time, "sleep"):
            fast_ui.hierarchy("SIM")
            fast_ui.hierarchy("SIM", max_age=fast_ui.HIERARCHY_REUSE)
            self.assertEqual(axe.call_count, 1)
            fast_ui.tap_point("SIM", 1, 1, 0)
            fast_ui.hierarchy("SIM", max_age=fast_ui.HIERARCHY_REUSE)
            fast_ui.hierarchy("SIM")
        self.assertEqual(axe.call_count, 4)  # describe, tap, describe, describe

    def test_flatten_skips_frame_dicts_and_recurses_children_only(self) -> None:
        tree = [{"type": "Application", "frame": {"x": 0, "y": 0, "width": 10, "height": 10},
                 "children": [{"type": "Button", "AXLabel": "Go", "frame": {"x": 1, "y": 2, "width": 4, "height": 4}}]}]
        nodes = list(fast_ui.flatten(tree))
        self.assertEqual([n.get("type") for n in nodes], ["Application", "Button"])

    def test_compact_node_drops_children_and_survives_missing_frame(self) -> None:
        node = {"type": "Button", "AXLabel": "Go", "AXUniqueId": "go", "AXValue": "1",
                "frame": {"x": 1, "y": 2, "width": 4, "height": 4}, "children": [{"type": "Image"}]}
        self.assertEqual(fast_ui.compact_node(node),
                         {"label": "Go", "type": "Button", "id": "go", "value": "1",
                          "frame": {"x": 1, "y": 2, "width": 4, "height": 4}, "center": [3.0, 4.0]})
        self.assertEqual(fast_ui.compact_node({"type": "Other"}), {"type": "Other"})

    def test_dump_file_is_flat_and_compact(self) -> None:
        nodes = [{"AXLabel": "Widgets", "type": "Button", "frame": {"x": 0, "y": 0, "width": 1, "height": 1},
                  "children": [{"type": "Image", "frame": {"x": 0, "y": 0, "width": 1, "height": 1}}]}]
        with tempfile.TemporaryDirectory() as raw, mock.patch.object(fast_ui, "hierarchy", return_value=nodes), \
                mock.patch.object(fast_ui.time, "sleep"):
            fast_ui.execute_action({"type": "dump", "name": "home"}, "SIM", Path(raw), 3, [])
            text = (Path(raw) / "home-ui.json").read_text()
        self.assertNotIn("children", text)
        self.assertIn('"center"', text)


def frame(x: float, y: float, w: float, h: float) -> dict:
    return {"x": x, "y": y, "width": w, "height": h}


# Shapes measured with AXe on iOS 27: a notification prompt replaces the tree with
# SpringBoard's (root label " "); an in-app alert keeps the app's root.
SYSTEM_PROMPT = [
    {"type": "Application", "AXLabel": " ", "frame": frame(0, 0, 402, 874)},
    {"type": "Sheet", "AXLabel": "“App” Would Like to Send You Notifications", "frame": frame(41, 344, 320, 214)},
    {"type": "Button", "AXLabel": "Don’t Allow", "frame": frame(57, 494, 140, 48)},
    {"type": "Button", "AXLabel": "Allow", "frame": frame(205, 494, 140, 48)},
]
IN_APP_ALERT = [
    {"type": "Application", "AXLabel": "App", "frame": frame(0, 0, 402, 874)},
    {"type": "Sheet", "AXLabel": "Confirm", "frame": frame(41, 388, 320, 126)},
    {"type": "Button", "AXLabel": "OK", "frame": frame(205, 450, 140, 48)},
]
IN_APP_ALLOW_BUTTON = [
    {"type": "Application", "AXLabel": "App", "frame": frame(0, 0, 402, 874)},
    {"type": "Button", "AXLabel": "Allow", "AXUniqueId": "inapp_allow", "frame": frame(16, 208, 370, 52)},
]


class SystemAlertTests(unittest.TestCase):
    def setUp(self) -> None:
        fast_ui._SYSTEM_ALERTS.clear()

    def test_system_alert_told_apart_from_in_app(self) -> None:
        self.assertEqual(fast_ui.system_alert(SYSTEM_PROMPT)["type"], "Sheet")
        self.assertIsNone(fast_ui.system_alert(IN_APP_ALERT))
        self.assertIsNone(fast_ui.system_alert(IN_APP_ALLOW_BUTTON))

    def test_tap_alert_ignores_plain_in_app_button(self) -> None:
        with mock.patch.object(fast_ui, "hierarchy", return_value=IN_APP_ALLOW_BUTTON), \
                mock.patch.object(fast_ui, "tap_point") as tap, \
                mock.patch.object(fast_ui.time, "sleep"), \
                mock.patch.object(fast_ui.time, "perf_counter", side_effect=itertools.count(0, 1)):
            result = fast_ui.execute_action(
                {"type": "tap_alert", "button": "Allow", "timeout": 3, "optional": True}, "SIM", Path("/tmp"), 1, []
            )
            with self.assertRaisesRegex(fast_ui.FastUIError, "no alert with a 'Allow' button"):
                fast_ui.execute_action({"type": "tap_alert", "button": "Allow", "timeout": 3}, "SIM", Path("/tmp"), 2, [])
        tap.assert_not_called()
        self.assertEqual(result, {"skipped": True})

    def test_tap_alert_taps_system_and_in_app_alerts(self) -> None:
        with mock.patch.object(fast_ui, "hierarchy", return_value=SYSTEM_PROMPT), \
                mock.patch.object(fast_ui, "tap_point") as tap:
            fast_ui.note_system_alert(SYSTEM_PROMPT)
            result = fast_ui.execute_action({"type": "tap_alert", "button": "Allow"}, "SIM", Path("/tmp"), 1, [])
        tap.assert_called_once_with("SIM", 275.0, 518.0, 0.15)
        self.assertTrue(result["system"])
        self.assertEqual(fast_ui._SYSTEM_ALERTS, {})
        with mock.patch.object(fast_ui, "hierarchy", return_value=IN_APP_ALERT), \
                mock.patch.object(fast_ui, "tap_point") as tap:
            result = fast_ui.execute_action({"type": "tap_alert", "button": "OK"}, "SIM", Path("/tmp"), 2, [])
        self.assertFalse(result["system"])

    def test_tap_alert_returns_at_once_when_auto_tap_pressed_it(self) -> None:
        fast_ui.AUTO_TAPPED.clear()
        with mock.patch.object(fast_ui, "hierarchy", side_effect=[SYSTEM_PROMPT, IN_APP_ALLOW_BUTTON]), \
                mock.patch.object(fast_ui, "tap_point") as tap:
            result = fast_ui.execute_action(
                {"type": "tap_alert", "button": "Allow", "timeout": 3, "optional": True}, "SIM", Path("/tmp"), 1, ["Allow"]
            )
        tap.assert_called_once()  # the auto-tap; the in-app Allow is never pressed
        self.assertTrue(result["auto_tapped"])

    def test_auto_tap_only_inside_system_alert(self) -> None:
        with mock.patch.object(fast_ui, "hierarchy", return_value=IN_APP_ALLOW_BUTTON), \
                mock.patch.object(fast_ui, "tap_point") as tap:
            fast_ui.wait_nodes("SIM", lambda nodes: True, 1, ["Allow"])
        tap.assert_not_called()

    def test_hierarchy_records_unhandled_system_alert(self) -> None:
        fast_ui._CURRENT_STEP[0] = "02_tap_label"
        fast_ui.note_system_alert(SYSTEM_PROMPT)
        fast_ui.note_system_alert(IN_APP_ALERT)
        self.assertEqual(list(fast_ui._SYSTEM_ALERTS.values()), ["02_tap_label"])


class ActionTests(unittest.TestCase):
    def test_tap_label_taps_matched_frame_without_axe_label_lookup(self) -> None:
        node = {"AXLabel": "Yes", "type": "Button", "frame": {"x": 10, "y": 20, "width": 100, "height": 40}}
        with mock.patch.object(fast_ui, "hierarchy", return_value=[node]), \
                mock.patch.object(fast_ui, "tap_point") as tap, \
                mock.patch.object(fast_ui, "axe") as axe:
            fast_ui.execute_action({"type": "tap_label", "label": "Yes"}, "SIM", Path("/tmp"), 1, [])
        tap.assert_called_once_with("SIM", 60.0, 40.0, 0.15)
        axe.assert_not_called()

    def test_optional_tap_label_skips_when_missing(self) -> None:
        with mock.patch.object(fast_ui, "hierarchy", return_value=[]), \
                mock.patch.object(fast_ui, "tap_point") as tap:
            result = fast_ui.execute_action(
                {"type": "tap_label", "label": "Nope", "optional": True}, "SIM", Path("/tmp"), 1, []
            )
        tap.assert_not_called()
        self.assertEqual(result, {"optional_missing": True})

    def test_dump_action_writes_labels_and_hierarchy(self) -> None:
        nodes = [{"AXLabel": "Widgets", "type": "Button", "frame": {"x": 0, "y": 0, "width": 1, "height": 1}}]
        with tempfile.TemporaryDirectory() as raw, mock.patch.object(fast_ui, "hierarchy", return_value=nodes), \
                mock.patch.object(fast_ui.time, "sleep"):
            artifacts = Path(raw)
            result = fast_ui.execute_action({"type": "dump", "name": "home"}, "SIM", artifacts, 3, [])
            self.assertEqual(result["labels"], ["Widgets"])
            self.assertTrue((artifacts / "home-ui.json").exists())

    def test_screenshot_closes_a_declared_prompt_before_capturing(self) -> None:
        prompt = {"AXLabel": "Don’t Allow", "type": "Button", "frame": {"x": 40, "y": 400, "width": 140, "height": 48}}
        calls = mock.Mock()
        with mock.patch.object(fast_ui, "hierarchy", side_effect=[[prompt], []]), \
                mock.patch.object(fast_ui, "tap_point", calls.tap), \
                mock.patch.object(fast_ui, "screenshot", calls.screenshot), \
                mock.patch.object(fast_ui.time, "sleep"):
            fast_ui.execute_action({"type": "screenshot", "name": "home.png", "stable": False}, "SIM", Path("/tmp"), 1, ["Don’t Allow"])
        self.assertEqual([call[0] for call in calls.mock_calls], ["tap", "screenshot"])
        calls.tap.assert_called_once_with("SIM", 110.0, 424.0, 0.08)

    def test_screenshot_reads_no_tree_when_the_flow_declares_no_prompt(self) -> None:
        with mock.patch.object(fast_ui, "hierarchy") as tree, mock.patch.object(fast_ui, "screenshot") as shot:
            fast_ui.execute_action({"type": "screenshot", "name": "home.png", "stable": False}, "SIM", Path("/tmp"), 1, [])
        tree.assert_not_called()
        shot.assert_called_once()

    @unittest.skipUnless(HAVE_PILLOW, "needs Pillow")
    def test_screenshot_waits_until_two_shots_match(self) -> None:
        result, kept = self.shoot_frames(["#000", "#fff", "#fff"], timeout=3)
        self.assertEqual(result, {"path": kept, "stable": True})
        from PIL import Image
        self.assertEqual(Image.open(kept).getpixel((5, 50)), (255, 255, 255))

    @unittest.skipUnless(HAVE_PILLOW, "needs Pillow")
    def test_screenshot_reports_a_screen_that_never_settles(self) -> None:
        result, _ = self.shoot_frames(itertools.cycle(["#000", "#fff"]), timeout=0.05)
        self.assertIs(result["stable"], False)

    def shoot_frames(self, colours, timeout: float) -> tuple[dict, str]:
        """A screenshot action whose simctl shots come out in `colours`, one per call."""
        from PIL import Image
        frames = iter(colours)

        def shoot(_udid: str, path: Path, _display: str | None = None) -> None:
            Image.new("RGB", (20, 100), next(frames)).save(path)

        folder = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, folder)
        with mock.patch.object(fast_ui, "screenshot", side_effect=shoot), mock.patch.object(fast_ui.time, "sleep"):
            result = fast_ui.execute_action({"type": "screenshot", "name": "home.png", "stable_timeout": timeout},
                                            "SIM", folder, 1, [])
        return result, str(folder / "home.png")

    def test_label_contains_matches_a_fragment(self) -> None:
        node = {"AXLabel": "Office, No Internet Connection", "type": "Cell", "frame": {}}
        self.assertTrue(fast_ui.matches(node, {"label_contains": "Office"}))
        self.assertFalse(fast_ui.matches(node, {"label_contains": "Office 2G"}))

    def test_matches_id_and_value(self) -> None:
        node = {"AXLabel": "Wi-Fi", "AXUniqueId": "wifiSwitch", "AXValue": "1", "type": "Switch", "frame": {}}
        self.assertTrue(fast_ui.matches(node, {"id": "wifiSwitch"}))
        self.assertTrue(fast_ui.matches(node, {"value": "1", "element_type": "Switch"}))
        self.assertFalse(fast_ui.matches(node, {"id": "other"}))

    def test_tap_label_accepts_id_and_label_contains(self) -> None:
        node = {"AXLabel": "Continue to app", "AXUniqueId": "cta", "type": "Button",
                "frame": {"x": 0, "y": 0, "width": 10, "height": 10}}
        with mock.patch.object(fast_ui, "hierarchy", return_value=[node]), \
                mock.patch.object(fast_ui, "tap_point") as tap:
            fast_ui.execute_action({"type": "tap_label", "id": "cta"}, "SIM", Path("/tmp"), 1, [])
            fast_ui.execute_action({"type": "tap_label", "label_contains": "Continue"}, "SIM", Path("/tmp"), 2, [])
        self.assertEqual(tap.call_count, 2)
        with self.assertRaisesRegex(fast_ui.FastUIError, "missing 'label' or 'id'"):
            fast_ui.execute_action({"type": "tap_label"}, "SIM", Path("/tmp"), 3, [])

    def test_wait_timeout_lists_types_and_explains_type_mismatch(self) -> None:
        nodes = [{"AXLabel": "Add Widget", "type": "StaticText", "frame": {"x": 0, "y": 10}}]
        with mock.patch.object(fast_ui, "hierarchy", return_value=nodes), mock.patch.object(fast_ui.time, "sleep"):
            with self.assertRaises(fast_ui.FastUIError) as caught:
                fast_ui.wait_selector("SIM", {"label": "Add Widget", "element_type": "Button"}, 0.01, [])
        self.assertIn("Add Widget (StaticText)", str(caught.exception))
        self.assertIn("exists as StaticText, not Button", str(caught.exception))

    def test_wait_timeout_suggests_close_labels(self) -> None:
        nodes = [{"AXLabel": "Widget Gallery", "type": "StaticText", "frame": {"x": 0, "y": 10}}]
        with mock.patch.object(fast_ui, "hierarchy", return_value=nodes), mock.patch.object(fast_ui.time, "sleep"):
            with self.assertRaises(fast_ui.FastUIError) as caught:
                fast_ui.wait_selector("SIM", {"label": "Widget gallery"}, 0.01, [])
        self.assertIn("closest labels: [Widget Gallery]", str(caught.exception))

    def test_tap_label_falls_back_to_the_only_node_with_that_label(self) -> None:
        node = {"AXLabel": "Add Widget", "type": "StaticText", "frame": {"x": 0, "y": 0, "width": 10, "height": 10}}
        with mock.patch.object(fast_ui, "hierarchy", return_value=[node]), mock.patch.object(fast_ui, "tap_point") as tap:
            result = fast_ui.execute_action({"type": "tap_label", "label": "Add Widget"}, "SIM", Path("/tmp"), 1, [])
        tap.assert_called_once_with("SIM", 5.0, 5.0, 0.15)
        self.assertEqual(result, {"fallback_type": "StaticText"})

    def test_tap_label_does_not_fall_back_when_ambiguous_or_type_explicit(self) -> None:
        a = {"AXLabel": "Add", "type": "StaticText", "frame": {"x": 0, "y": 0, "width": 10, "height": 10}}
        b = {"AXLabel": "Add", "type": "Image", "frame": {"x": 0, "y": 20, "width": 10, "height": 10}}
        with mock.patch.object(fast_ui, "hierarchy", return_value=[a, b]), mock.patch.object(fast_ui.time, "sleep"), \
                mock.patch.object(fast_ui, "tap_point") as tap:
            with self.assertRaises(fast_ui.FastUIError):
                fast_ui.execute_action({"type": "tap_label", "label": "Add", "timeout": 0.01}, "SIM", Path("/tmp"), 1, [])
            with self.assertRaises(fast_ui.FastUIError):
                fast_ui.execute_action({"type": "tap_label", "label": "Add Widget", "element_type": "Button", "timeout": 0.01},
                                       "SIM", Path("/tmp"), 2, [])
        tap.assert_not_called()

    def test_tap_label_never_falls_back_to_the_application_root(self) -> None:
        root = {"AXLabel": "Demo App", "type": "Application", "frame": {"x": 0, "y": 0, "width": 400, "height": 800}}
        with mock.patch.object(fast_ui, "hierarchy", return_value=[root]), mock.patch.object(fast_ui.time, "sleep"), \
                mock.patch.object(fast_ui, "tap_point") as tap:
            with self.assertRaises(fast_ui.FastUIError):
                fast_ui.execute_action({"type": "tap_label", "label": "Demo App", "timeout": 0.01}, "SIM", Path("/tmp"), 1, [])
        tap.assert_not_called()

    def test_long_press_holds_the_resolved_node(self) -> None:
        node = {"AXLabel": "Weather", "type": "Other", "frame": {"x": 0, "y": 0, "width": 10, "height": 10}}
        with mock.patch.object(fast_ui, "hierarchy", return_value=[node]), mock.patch.object(fast_ui, "axe") as axe, \
                mock.patch.object(fast_ui.time, "sleep"):
            result = fast_ui.execute_action({"type": "long_press", "label": "Weather"}, "SIM", Path("/tmp"), 1, [])
        axe.assert_called_once_with("SIM", "touch", "-x", "5.00", "-y", "5.00", "--down", "--up", "--delay", "1.0")
        self.assertEqual(result, {"fallback_type": "Other"})

    def test_long_press_at_a_point_takes_a_duration(self) -> None:
        with mock.patch.object(fast_ui, "hierarchy") as tree, mock.patch.object(fast_ui, "axe") as axe, \
                mock.patch.object(fast_ui.time, "sleep"):
            fast_ui.execute_action({"type": "long_press", "x": 40, "y": 80, "duration": 2}, "SIM", Path("/tmp"), 1, [])
        tree.assert_not_called()
        axe.assert_called_once_with("SIM", "touch", "-x", "40.00", "-y", "80.00", "--down", "--up", "--delay", "2.0")

    def test_long_press_needs_a_selector_or_a_point(self) -> None:
        with self.assertRaisesRegex(fast_ui.FastUIError, "long_press needs"):
            fast_ui.execute_action({"type": "long_press", "x": 40}, "SIM", Path("/tmp"), 1, [])

    def run_gesture(self, action: dict, nodes: list | None = None) -> mock.Mock:
        with mock.patch.object(fast_ui, "hierarchy", return_value=nodes or []), \
                mock.patch.object(fast_ui, "axe") as axe, mock.patch.object(fast_ui, "command") as cmd, \
                mock.patch.object(fast_ui.time, "sleep"):
            fast_ui.execute_action(action, "SIM", Path("/tmp"), 1, [])
        axe.command = cmd
        return axe

    SCREEN = [{"AXLabel": "Demo", "type": "Application", "frame": {"x": 0, "y": 0, "width": 400, "height": 800}}]

    def test_double_tap_sends_both_taps_in_one_batch(self) -> None:
        node = {"AXLabel": "Photo", "type": "Image", "frame": {"x": 0, "y": 0, "width": 10, "height": 10}}
        axe = self.run_gesture({"type": "double_tap", "label": "Photo"}, [node])
        axe.assert_called_once_with("SIM", "batch", "--step", "sleep 0.3", "--step", "tap -x 5.00 -y 5.00",
                                    "--step", "sleep 0.08", "--step", "tap -x 5.00 -y 5.00", "--step", "sleep 0.3")
        axe = self.run_gesture({"type": "double_tap", "x": 40, "y": 80})
        axe.assert_called_once_with("SIM", "batch", "--step", "sleep 0.3", "--step", "tap -x 40.00 -y 80.00",
                                    "--step", "sleep 0.08", "--step", "tap -x 40.00 -y 80.00", "--step", "sleep 0.3")
        with self.assertRaisesRegex(fast_ui.FastUIError, "double_tap needs"):
            self.run_gesture({"type": "double_tap", "x": 40})

    def test_drag_moves_between_points_or_selectors(self) -> None:
        axe = self.run_gesture({"type": "drag", "from": [10, 20], "to": [30, 40], "hold": 0})
        axe.assert_called_once_with("SIM", "drag", "--start-x", "10.00", "--start-y", "20.00", "--end-x", "30.00",
                                    "--end-y", "40.00", "--duration", "0.8")
        row = {"AXLabel": "Milk", "type": "Cell", "frame": {"x": 0, "y": 100, "width": 400, "height": 40}}
        axe = self.run_gesture({"type": "drag", "from": {"label": "Milk"}, "to": [200, 400]}, [row])
        axe.assert_called_once_with("SIM", "batch", "--step", "touch -x 200.00 -y 120.00 --down", "--step", "sleep 0.6",
                                    "--step", "swipe --start-x 200.00 --start-y 120.00 --end-x 200.00 --end-y 400.00 --duration 0.8",
                                    "--step", "touch -x 200.00 -y 400.00 --up")

    def test_screen_is_the_application_frame_not_a_taller_scroll_content(self) -> None:
        content = {"AXLabel": "", "type": "Group", "frame": {"x": 0, "y": -900, "width": 400, "height": 2400}}
        self.assertEqual(fast_ui.screen_box(self.SCREEN + [content]), (0.0, 0.0, 400.0, 800.0))
        self.assertEqual(fast_ui.swipe_points({"direction": "up"}, [content] + self.SCREEN, 1), ([200.0, 560.0], [200.0, 240.0]))

    def test_edge_swipe_starts_on_the_edge(self) -> None:
        self.assertEqual(fast_ui.edge_points("left", 0.5, 0.5, (0, 0, 400, 800)), ([1.0, 400.0], [200.0, 400.0]))
        self.assertEqual(fast_ui.edge_points("top", 0.9, 0.5, (0, 0, 400, 800)), ([360.0, 1.0], [360.0, 400.0]))
        self.assertEqual(fast_ui.edge_points("bottom", 0.5, 0.25, (0, 0, 400, 800)), ([200.0, 799.0], [200.0, 600.0]))
        self.assertEqual(fast_ui.edge_points("right", 0.25, 0.5, (0, 0, 400, 800)), ([399.0, 200.0], [200.0, 200.0]))
        # Measured on iOS 26.5: a plain `axe swipe` or `axe drag` misses the system edge gestures
        # (home swipe on the lock screen: 1 in 3); a finger put down first, then moved, gets them.
        # The default travel is 80 %: on an iPhone a back swipe that stops at half the screen springs back.
        for edge, start, end in (("left", [1.0, 400.0], [320.0, 400.0]), ("bottom", [200.0, 799.0], [200.0, 160.0])):
            with mock.patch.object(fast_ui, "drag") as drag, mock.patch.object(fast_ui, "hierarchy", return_value=self.SCREEN):
                fast_ui.execute_action({"type": "edge_swipe", "edge": edge}, "SIM", Path("/tmp"), 1, [])
            drag.assert_called_once_with("SIM", start, end, 0.05, 0.3, 0.15)
        with self.assertRaisesRegex(fast_ui.FastUIError, "edge must be"):
            fast_ui.edge_points("middle", 0.5, 0.5, (0, 0, 400, 800))

    def test_iphone_only_gestures_say_so_on_the_simulator(self) -> None:
        for action in ({"type": "pinch", "scale": 2}, {"type": "rotate", "radians": 1}, {"type": "two_finger_tap"},
                       {"type": "two_finger_drag", "dy": -0.25},
                       {"type": "orientation", "value": "landscape_left"},
                       {"type": "press_button", "button": "volume_up"}):
            with self.subTest(action=action["type"]), self.assertRaisesRegex(fast_ui.FastUIError, "Simulator"):
                self.run_gesture(action)

    def test_key_combo_holds_the_modifiers(self) -> None:
        self.run_gesture({"type": "key_combo", "key": "a", "modifiers": ["command"]}).assert_called_once_with(
            "SIM", "key-combo", "--modifiers", "227", "--key", "4")
        self.run_gesture({"type": "key_combo", "key": "left", "modifiers": ["option", "shift"]}).assert_called_once_with(
            "SIM", "key-combo", "--modifiers", "226,225", "--key", "80")
        self.run_gesture({"type": "key_combo", "key": "0", "modifiers": ["control"]}).assert_called_once_with(
            "SIM", "key-combo", "--modifiers", "224", "--key", "39")
        with self.assertRaisesRegex(fast_ui.FastUIError, "modifiers must be"):
            self.run_gesture({"type": "key_combo", "key": "a", "modifiers": ["hyper"]})
        with self.assertRaisesRegex(fast_ui.FastUIError, "key must be"):
            self.run_gesture({"type": "key_combo", "key": "ab", "modifiers": ["command"]})

    def test_press_key_has_arrows_and_siri_is_a_button(self) -> None:
        self.run_gesture({"type": "press_key", "key": "up", "count": 2}).assert_called_once_with(
            "SIM", "batch", "--step", "sleep 0.3", "--step", "key 82", "--step", "sleep 0.05",
            "--step", "key 82", "--step", "sleep 0.05", "--step", "sleep 0.3")
        # Siri answers a held press, as on an iPhone; AXe's default tap of the button does nothing.
        self.run_gesture({"type": "press_button", "button": "siri"}).assert_called_once_with(
            "SIM", "button", "siri", "--duration", "1.5")

    def test_clear_text_selects_all_in_the_field_and_reports_what_is_left(self) -> None:
        caption = {"AXLabel": "Name", "type": "StaticText", "frame": {"x": 0, "y": 60, "width": 200, "height": 20}}
        field = {"AXLabel": "Name", "type": "TextField", "AXValue": "hello", "frame": {"x": 0, "y": 100, "width": 200, "height": 40}}
        emptied = {**field, "AXValue": "Your name"}
        trees = [self.SCREEN + [caption, field], self.SCREEN + [caption, emptied]]
        with mock.patch.object(fast_ui, "hierarchy", side_effect=lambda udid, max_age=0.0: trees.pop(0) if len(trees) > 1 else trees[0]), \
                mock.patch.object(fast_ui, "tap_point") as tap, mock.patch.object(fast_ui, "axe") as axe, \
                mock.patch.object(fast_ui.time, "sleep"):
            result = fast_ui.execute_action({"type": "clear_text", "label": "Name"}, "SIM", Path("/tmp"), 1, [])
        # The field, not the caption above it; near its trailing edge, where the caret should go.
        self.assertEqual(tap.call_args.args[:3], ("SIM", 170.0, 120.0))
        # Select all and delete in one AXe batch led by a sleep, then what the field still shows
        # (the placeholder) is deleted from the end.
        self.assertIn("key-combo --modifiers 227 --key 4", axe.call_args_list[0].args)
        self.assertIn("key 42", axe.call_args_list[0].args)
        # AXe shows a placeholder as the value, so the engine reports what the field shows now.
        self.assertEqual(result, {"value": "Your name"})

    def test_press_key_count_zero_still_presses_once(self) -> None:
        self.run_gesture({"type": "press_key", "key": "tab", "count": 0}).assert_called_once_with(
            "SIM", "batch", "--step", "sleep 0.3", "--step", "key 43", "--step", "sleep 0.05", "--step", "sleep 0.3")

    def test_slider_ax_cannot_pick_says_what_to_do(self) -> None:
        ambiguous = fast_ui.FastUIError("command failed (1) axe slider: Error: Multiple (2) accessibility elements matched --id 'S'.")
        slider = [{"AXUniqueId": "S", "type": "Slider", "frame": {"x": 20, "y": 300, "width": 300, "height": 30}}]
        with mock.patch.object(fast_ui, "axe", side_effect=ambiguous), mock.patch.object(fast_ui.time, "sleep"), \
                mock.patch.object(fast_ui, "hierarchy", return_value=slider):
            with self.assertRaisesRegex(fast_ui.FastUIError, "several elements.*drag.*iPhone"):
                fast_ui.execute_action({"type": "set_slider", "id": "S", "value": 1}, "SIM", Path("/tmp"), 1, [])

    def test_keys_buttons_slider_and_shake(self) -> None:
        self.run_gesture({"type": "press_key", "key": "delete", "count": 3}).assert_called_once_with(
            "SIM", "batch", "--step", "sleep 0.3", *["--step", "key 42", "--step", "sleep 0.05"] * 3, "--step", "sleep 0.3")
        self.run_gesture({"type": "press_key", "key": "return"}).assert_called_once_with(
            "SIM", "batch", "--step", "sleep 0.3", "--step", "key 40", "--step", "sleep 0.05", "--step", "sleep 0.3")
        with self.assertRaisesRegex(fast_ui.FastUIError, "key must be one of"):
            self.run_gesture({"type": "press_key", "key": "f13"})
        self.run_gesture({"type": "press_button", "button": "home"}).assert_called_once_with(
            "SIM", "button", "home", "--duration", "0.3")
        # AXe's default press locks the screen but is too short to wake it again.
        self.run_gesture({"type": "press_button", "button": "lock"}).assert_called_once_with(
            "SIM", "button", "lock", "--duration", "0.3")
        frame = {"x": 20, "y": 300, "width": 300, "height": 30}
        volume = [{"AXUniqueId": "volume", "type": "Slider", "AXValue": "25%", "frame": frame}]
        brightness = [{"AXLabel": "Brightness", "type": "Slider", "AXValue": "100%", "frame": frame}]
        self.run_gesture({"type": "set_slider", "id": "volume", "value": 0.25}, volume).assert_called_once_with(
            "SIM", "slider", "--id", "volume", "--element-type", "Slider", "--value", "25", check=False)
        self.run_gesture({"type": "set_slider", "label": "Brightness", "value": 1}, brightness).assert_called_once_with(
            "SIM", "slider", "--label", "Brightness", "--element-type", "Slider", "--value", "100", check=False)
        axe = self.run_gesture({"type": "shake"})
        axe.command.assert_called_once_with(["xcrun", "simctl", "spawn", "SIM", "notifyutil", "-p", "com.apple.UIKit.SimulatorShake"])

    def test_wait_settled_returns_true_when_two_polls_match(self) -> None:
        a = [{"AXLabel": "A", "type": "Button", "frame": {"x": 0, "y": 0, "width": 1, "height": 1}}]
        b = [{"AXLabel": "A", "type": "Button", "frame": {"x": 0, "y": 5, "width": 1, "height": 1}}]
        with mock.patch.object(fast_ui, "hierarchy", side_effect=[a, b, b, b]), mock.patch.object(fast_ui.time, "sleep"):
            self.assertTrue(fast_ui.wait_settled("SIM", timeout=5, stable_for=0))

    def test_wait_settled_gives_up_quietly_on_a_moving_screen(self) -> None:
        frames = itertools.count()
        moving = lambda udid, max_age=0.0: [  # noqa: E731
            {"AXLabel": "A", "type": "Image", "frame": {"x": 0, "y": next(frames), "width": 1, "height": 1}}
        ]
        with mock.patch.object(fast_ui, "hierarchy", side_effect=moving), mock.patch.object(fast_ui.time, "sleep"):
            self.assertFalse(fast_ui.wait_settled("SIM", timeout=0.01))

    def test_settle_flag_on_tap_records_result(self) -> None:
        node = {"AXLabel": "Go", "type": "Button", "frame": {"x": 0, "y": 0, "width": 2, "height": 2}}
        with mock.patch.object(fast_ui, "hierarchy", return_value=[node]), mock.patch.object(fast_ui, "tap_point"), \
                mock.patch.object(fast_ui, "wait_settled", return_value=True) as settled:
            result = fast_ui.execute_action({"type": "tap_label", "label": "Go", "settle": True}, "SIM", Path("/tmp"), 1, [])
        settled.assert_called_once()
        self.assertEqual(result, {"settled": True})

    def test_simulator_lifecycle_actions_call_simctl_and_axe(self) -> None:
        with mock.patch.object(fast_ui, "command") as cmd, mock.patch.object(fast_ui, "axe") as axe:
            fast_ui.execute_action({"type": "type_text", "text": "hello"}, "SIM", Path("/tmp"), 1, [], {}, "com.x")
            fast_ui.execute_action({"type": "launch", "launch_arguments": ["-flag"]}, "SIM", Path("/tmp"), 2, [], {}, "com.x")
            fast_ui.execute_action({"type": "terminate", "app": "com.apple.Preferences"}, "SIM", Path("/tmp"), 3, [], {}, "com.x")
            fast_ui.execute_action({"type": "open_url", "url": "myapp://home"}, "SIM", Path("/tmp"), 4, [], {}, "com.x")
        axe.assert_called_once_with("SIM", "batch", "--step", "sleep 0.3", "--step", "type hello", "--step", "sleep 0.3")
        self.assertEqual(cmd.call_args_list[0].args[0], ["xcrun", "simctl", "launch", "SIM", "com.x", "-flag"])
        self.assertEqual(cmd.call_args_list[1].args[0], ["xcrun", "simctl", "terminate", "SIM", "com.apple.Preferences"])
        self.assertEqual(cmd.call_args_list[2].args[0], ["xcrun", "simctl", "openurl", "SIM", "myapp://home"])
        with self.assertRaisesRegex(fast_ui.FastUIError, "needs 'app'"):
            fast_ui.execute_action({"type": "launch"}, "SIM", Path("/tmp"), 5, [], {}, "")

    def test_swipe_direction_uses_the_screen_frame(self) -> None:
        nodes = [
            {"AXLabel": "App", "type": "Application", "frame": {"x": 0, "y": 0, "width": 400, "height": 800}},
            {"AXLabel": "Row", "type": "Button", "frame": {"x": 0, "y": 100, "width": 400, "height": 40}},
        ]
        self.assertEqual(fast_ui.swipe_points({"direction": "up"}, nodes, 1), ([200.0, 560.0], [200.0, 240.0]))
        self.assertEqual(fast_ui.swipe_points({"direction": "left"}, nodes, 1), ([320.0, 400.0], [80.0, 400.0]))
        with self.assertRaises(fast_ui.FastUIError):
            fast_ui.swipe_points({"direction": "sideways"}, nodes, 1)

    def test_scroll_to_swipes_until_the_selector_shows(self) -> None:
        screen = {"AXLabel": "", "type": "Application", "frame": {"x": 0, "y": 0, "width": 400, "height": 800}}
        target = {"AXLabel": "Configure Proxy", "type": "Cell", "frame": {"x": 0, "y": 600, "width": 400, "height": 44}}
        with mock.patch.object(fast_ui, "hierarchy", side_effect=[[screen], [screen], [screen, target]]), \
                mock.patch.object(fast_ui, "swipe") as swipe:
            fast_ui.execute_action({"type": "scroll_to", "label": "Configure Proxy"}, "SIM", Path("/tmp"), 1, [])
        self.assertEqual(swipe.call_count, 2)

    def test_scroll_to_fails_after_max_swipes(self) -> None:
        screen = {"AXLabel": "Wi-Fi", "type": "Application", "frame": {"x": 0, "y": 0, "width": 400, "height": 800}}
        with mock.patch.object(fast_ui, "hierarchy", return_value=[screen]), \
                mock.patch.object(fast_ui, "swipe") as swipe:
            with self.assertRaisesRegex(fast_ui.FastUIError, "not found after 2 swipes"):
                fast_ui.execute_action(
                    {"type": "scroll_to", "label": "Nope", "max_swipes": 2}, "SIM", Path("/tmp"), 1, []
                )
        self.assertEqual(swipe.call_count, 2)

    def test_scroll_to_stops_at_the_end_of_the_list(self) -> None:
        screen = {"AXLabel": "Wi-Fi", "type": "Application", "frame": {"x": 0, "y": 0, "width": 400, "height": 800}}
        with mock.patch.object(fast_ui, "hierarchy", return_value=[screen]), \
                mock.patch.object(fast_ui, "swipe") as swipe:
            with self.assertRaisesRegex(fast_ui.FastUIError, "not found after 2 swipes; the screen stopped moving"):
                fast_ui.execute_action({"type": "scroll_to", "label": "Nope"}, "SIM", Path("/tmp"), 1, [])
        self.assertEqual(swipe.call_count, 2)

    def test_taps_prefer_a_match_on_screen(self) -> None:
        screen = {"AXLabel": "", "type": "Application", "frame": {"x": 0, "y": 0, "width": 400, "height": 800}}
        above = {"AXLabel": "Edit", "type": "Button", "frame": {"x": 0, "y": -300, "width": 100, "height": 40}}
        shown = {"AXLabel": "Edit", "type": "Button", "frame": {"x": 0, "y": 300, "width": 100, "height": 40}}
        with mock.patch.object(fast_ui, "hierarchy", return_value=[screen, above, shown]), \
                mock.patch.object(fast_ui, "tap_point") as tap:
            fast_ui.execute_action({"type": "tap_label", "label": "Edit"}, "SIM", Path("/tmp"), 1, [])
            fast_ui.execute_action({"type": "tap_first", "label": "Edit"}, "SIM", Path("/tmp"), 2, [])
        self.assertEqual([call.args[1:3] for call in tap.call_args_list], [(50.0, 320.0), (50.0, 320.0)])

    def test_file_link_is_an_absolute_clickable_url(self) -> None:
        with tempfile.TemporaryDirectory() as raw:
            folder = Path(raw) / "evidence run"
            folder.mkdir()
            link = fast_ui.file_link(folder)
        self.assertTrue(link.startswith("file:///"))
        self.assertTrue(link.endswith("/evidence%20run"))

    def test_wait_timeout_error_lists_visible_labels(self) -> None:
        nodes = [{"AXLabel": "Widgets"}, {"AXLabel": "Smart"}]
        with mock.patch.object(fast_ui, "hierarchy", return_value=nodes), \
                mock.patch.object(fast_ui.time, "sleep"):
            with self.assertRaises(fast_ui.FastUIError) as caught:
                fast_ui.wait_selector("SIM", {"label": "Missing"}, 0.01, [])
        self.assertIn("Smart", str(caught.exception))
        self.assertIn("Widgets", str(caught.exception))


def prompt_sheet(title: str, *buttons: str) -> list[dict]:
    """A system prompt as describe-ui reports it on iOS 26: a Sheet titled with the prompt's
    title, the title again as StaticText, and the buttons stacked inside the sheet."""
    nodes = [
        {"AXLabel": title, "type": "Sheet", "frame": {"x": 27.5, "y": 131.5, "width": 320, "height": 404}},
        {"AXLabel": title, "type": "StaticText", "frame": {"x": 57.5, "y": 245.5, "width": 260, "height": 64.5}},
    ]
    for offset, label in enumerate(buttons):
        nodes.append({"AXLabel": label, "type": "Button",
                      "frame": {"x": 43.5, "y": 360 + 56 * offset, "width": 288, "height": 48}})
    return nodes


def sim_tree(app: str, *nodes: dict) -> str:
    root = {"AXLabel": app, "type": "Application", "frame": {"x": 0, "y": 0, "width": 400, "height": 800},
            "children": list(nodes)}
    return json.dumps([root])


def button(label: str, y: float = 300) -> dict:
    return {"AXLabel": label, "type": "Button", "frame": {"x": 20, "y": y, "width": 200, "height": 44}}


class FakeAxe:
    """describe-ui serves the given trees in order (the last one repeats); gestures succeed."""

    def __init__(self, *trees: str) -> None:
        self.trees = list(trees)
        self.calls: list[tuple[str, ...]] = []

    def __call__(self, udid: str, *args: str, check: bool = True) -> mock.Mock:
        self.calls.append(args)
        if args[0] == "describe-ui":
            tree = self.trees.pop(0) if len(self.trees) > 1 else self.trees[0]
            return mock.Mock(stdout=tree, returncode=0, stderr="")
        return mock.Mock(stdout="", returncode=0, stderr="")


class SimulatorTrailTests(unittest.TestCase):
    A = sim_tree("Demo", button("Go"), button("Help", 400))
    B = sim_tree("Demo", button("Done"), button("Back", 400))

    def setUp(self) -> None:
        fast_ui.invalidate_hierarchy("SIM")
        fast_ui.TRAIL = fast_ui_map.Trail("com.example.app")
        self.addCleanup(setattr, fast_ui, "TRAIL", None)
        sleep = mock.patch.object(fast_ui.time, "sleep")
        sleep.start()
        self.addCleanup(sleep.stop)

    def run_actions(self, fake: FakeAxe, *actions: dict, prompts: list | None = None) -> list[dict]:
        with mock.patch.object(fast_ui, "axe", side_effect=fake):
            for index, action in enumerate(actions, start=1):
                fast_ui.execute_action(action, "SIM", Path("/tmp"), index, prompts or [])
        return fast_ui.TRAIL.finish()

    @staticmethod
    def kinds(trail: list[dict]) -> list[str]:
        return [entry["gesture"]["type"] if "gesture" in entry else next(iter(entry)) for entry in trail]

    def test_trail_keeps_the_read_before_each_gesture(self) -> None:
        loading = sim_tree("Demo", button("Help", 400))
        trail = self.run_actions(FakeAxe(loading, loading, self.A), {"type": "wait", "label": "Go"},
                                 {"type": "tap_label", "label": "Go"})
        self.assertEqual(self.kinds(trail), ["screen", "tap_label"])
        self.assertEqual([node["label"] for node in trail[0]["screen"]["nodes"]], ["Go", "Help"])

    def test_trail_skips_prompt_taps_and_scroll_inner_swipes(self) -> None:
        prompt = sim_tree("Demo", *prompt_sheet(NOTIFICATIONS, "Allow", "Don’t Allow"))
        bottom = sim_tree("Demo", button("Done"), button("Bottom", 700))
        fake = FakeAxe(prompt, self.A, self.B, self.B, bottom)
        trail = self.run_actions(fake, {"type": "tap_label", "label": "Go"}, {"type": "scroll_to", "label": "Bottom"},
                                 prompts=["Allow"])
        self.assertEqual([entry["gesture"]["type"] for entry in trail if "gesture" in entry], ["tap_label", "scroll_to"])
        self.assertEqual(sum(1 for call in fake.calls if call[0] == "swipe"), 2)

    def test_trail_marks_gesture_without_read(self) -> None:
        trail = self.run_actions(FakeAxe(self.A), {"type": "tap_label", "label": "Go"}, {"type": "tap_point", "x": 5, "y": 5})
        self.assertEqual(self.kinds(trail), ["screen", "tap_label", "tap_point"])
        self.assertNotIn("from", trail[1])
        self.assertIsNone(trail[2]["from"])

    def test_tap_nearest_starts_from_the_screen_it_tapped(self) -> None:
        action = {"type": "tap_nearest", "target": {"label": "Help"}, "anchor": {"label": "Go"}, "success": {"label": "Done"}}
        trail = self.run_actions(FakeAxe(self.A, self.B), action)
        self.assertEqual(self.kinds(trail), ["screen", "tap_nearest", "screen"])
        self.assertEqual(trail[0]["screen"]["nodes"][0]["label"], "Go")
        self.assertEqual(trail[2]["screen"]["nodes"][0]["label"], "Done")

    def test_timed_out_selector_records_no_gesture(self) -> None:
        with self.assertRaises(fast_ui.FastUIError):
            self.run_actions(FakeAxe(self.A), {"type": "tap_label", "label": "Missing", "timeout": 0.01})
        self.assertEqual(self.kinds(fast_ui.TRAIL.finish()), ["screen"])

    def test_optional_tap_label_without_target_records_no_gesture(self) -> None:
        with mock.patch.object(fast_ui, "axe", side_effect=FakeAxe(self.A)):
            result = fast_ui.execute_action({"type": "tap_label", "label": "Missing", "optional": True}, "SIM", Path("/tmp"), 1, [])
        self.assertEqual(result, {"optional_missing": True})
        self.assertEqual(self.kinds(fast_ui.TRAIL.finish()), ["screen"])

    def test_reads_of_another_app_break_the_trail(self) -> None:
        fast_ui.TRAIL.gesture({"type": "launch"})
        safari = sim_tree("Safari", button("Address"))
        trail = self.run_actions(FakeAxe(self.A, safari), {"type": "tap_label", "label": "Go"}, {"type": "wait", "label": "Address"})
        self.assertEqual(self.kinds(trail), ["launch", "screen", "tap_label", "break"])
        self.assertEqual(trail[1]["screen"]["app"], "com.example.app")

    def test_expect_is_skipped_after_an_optional_tap_that_found_nothing(self) -> None:
        self.run_actions(FakeAxe(self.A), {"type": "tap_label", "label": "Missing", "optional": True,
                                          "expect": {"label": "Nope"}, "expect_timeout": 0.01})

    def test_expect_guards_the_screen_an_action_leads_to(self) -> None:
        self.run_actions(FakeAxe(self.A, self.B), {"type": "tap_label", "label": "Go", "expect": {"label": "Done"}})
        fast_ui.invalidate_hierarchy("SIM")
        with self.assertRaisesRegex(fast_ui.FastUIError, r"step 1: expected \{\"label\":\"Nope\"\} after tap_label.*visible labels"):
            self.run_actions(FakeAxe(self.A, self.B), {"type": "tap_label", "label": "Go", "expect": {"label": "Nope"},
                                                       "expect_timeout": 0.01})

    def sim_do(self, *argv: str, trees: tuple = (), env: dict | None = None) -> tuple[int, str, mock.Mock]:
        out = io.StringIO()
        err = io.StringIO()
        fake = FakeAxe(*(trees or (self.A, self.B)))
        with tempfile.TemporaryDirectory() as raw, mock.patch.dict(fast_ui.os.environ, env or {}), \
                mock.patch.object(fast_ui, "ensure_booted") as booted, mock.patch.object(fast_ui, "ensure_device_hub") as hub, \
                mock.patch.object(fast_ui, "command") as cmd, \
                mock.patch.object(fast_ui, "axe", side_effect=fake) as axe, mock.patch.object(fast_ui, "record") as record, \
                contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
            code = fast_ui.run_do([*argv, "--out", raw])
        axe.err = err.getvalue()
        axe.hub = hub
        axe.record = record
        axe.booted = booted
        axe.command = cmd
        return code, out.getvalue(), axe

    def test_sim_do_acts_on_the_current_screen(self) -> None:
        code, out, axe = self.sim_do('{"type":"tap_label","label":"Go"}', "--simulator", "SIM")
        self.assertEqual((code, out), (0, 'PASS tap_label labels=["Demo", "Done", "Back"]\n'))
        # A booted simulator skips `simctl bootstatus` (0.3 s a step); Device Hub is still checked.
        axe.booted.assert_not_called()
        axe.hub.assert_called_once_with("SIM")
        axe.command.assert_not_called()  # no build, install, launch or preferences
        axe.record.assert_not_called()  # no --app: no screen map

    def test_sim_do_stops_at_the_failing_step(self) -> None:
        code, out, _ = self.sim_do('[{"type":"tap_label","label":"Go"},{"type":"tap_label","label":"Missing","timeout":0.01}]',
                                   "--simulator", "SIM")
        self.assertEqual(code, 1)
        self.assertTrue(out.startswith("FAIL actions=2 step=2 type=tap_label error="), out)
        self.assertTrue(out.rstrip().endswith('labels=["Demo", "Done", "Back"]'), out)

    def test_sim_do_takes_the_simulator_and_app_from_the_environment(self) -> None:
        code, out, axe = self.sim_do('{"type":"tap_label","label":"Go"}',
                                     env={"FAST_SIMULATOR": "SIM-ENV", "FAST_UI_APP": "com.example.app"})
        self.assertEqual(code, 0)
        axe.hub.assert_called_once_with("SIM-ENV")
        trail, engine = axe.record.call_args.args
        self.assertEqual((engine, trail[0]["screen"]["app"]), ("simulator", "com.example.app"))
        with mock.patch.dict(fast_ui.os.environ, {}, clear=False):
            fast_ui.os.environ.pop("FAST_SIMULATOR", None)
            code, out, axe = self.sim_do('{"type":"wait","label":"Go"}')
        self.assertEqual((code, out), (1, ""))
        self.assertIn("needs --simulator", axe.err)

    def test_sim_do_refuses_a_destructive_step_in_a_batch(self) -> None:
        code, out, axe = self.sim_do('[{"type":"tap_label","label":"Edit"},{"type":"tap_label","label":"Delete"}]',
                                     "--simulator", "SIM")
        self.assertEqual(code, 1)
        self.assertIn("step 2: 'Delete' looks destructive", axe.err)
        axe.assert_not_called()

    def test_sim_do_reports_bad_input_as_a_fail_line(self) -> None:
        for argument, message in (("{not json", "Expecting property name"), ('["a"]', "each action must be a JSON object"),
                                  ('{"type":"tap_label","label":"Go","expect":"Done"}', "expect must be a selector object")):
            with self.subTest(argument=argument):
                code, out, axe = self.sim_do(argument, "--simulator", "SIM")
                self.assertEqual((code, out), (1, ""))
                self.assertIn(message, axe.err)
                axe.assert_not_called()

    def test_sim_do_keeps_pass_when_only_the_final_read_fails(self) -> None:
        good = FakeAxe(self.A)

        def flaky(udid, *args, check=True):
            if args[0] == "describe-ui" and flaky.reads >= 1:
                raise fast_ui.FastUIError("describe-ui failed")
            flaky.reads += args[0] == "describe-ui"
            return good(udid, *args, check=check)
        flaky.reads = 0
        out = io.StringIO()
        with tempfile.TemporaryDirectory() as raw, mock.patch.object(fast_ui, "ensure_booted"), \
                mock.patch.object(fast_ui, "axe", side_effect=flaky), mock.patch.object(fast_ui.time, "sleep"), \
                contextlib.redirect_stdout(out):
            code = fast_ui.run_do(['{"type":"tap_label","label":"Go"}', "--simulator", "SIM", "--out", raw])
        self.assertEqual(code, 0)
        self.assertTrue(out.getvalue().startswith("PASS tap_label read=failed (describe-ui failed"), out.getvalue())

    def test_sim_do_reuses_the_read_its_last_step_just_made(self) -> None:
        code, _, axe = self.sim_do('{"type":"wait","label":"Go"}', "--simulator", "SIM", trees=(self.A,))
        self.assertEqual(code, 0)
        self.assertEqual(sum(1 for call in axe.call_args_list if call.args[1] == "describe-ui"), 1)

    def test_sim_do_boots_a_shut_down_simulator_and_runs_from_the_start(self) -> None:
        good = FakeAxe(self.A, self.B)

        def shut_down_once(udid, *args, check=True):
            if not shut_down_once.booted:
                raise fast_ui.FastUIError("Error: Cannot run accessibility commands against SIM as it is not booted")
            return good(udid, *args, check=check)
        shut_down_once.booted = False
        out = io.StringIO()
        with tempfile.TemporaryDirectory() as raw, mock.patch.object(fast_ui, "ensure_device_hub"), \
                mock.patch.object(fast_ui, "ensure_booted", side_effect=lambda udid: setattr(shut_down_once, "booted", True)) as booted, \
                mock.patch.object(fast_ui, "axe", side_effect=shut_down_once), mock.patch.object(fast_ui.time, "sleep") as sleep, \
                contextlib.redirect_stdout(out):
            code = fast_ui.run_do(['{"type":"tap_label","label":"Go"}', "--simulator", "SIM", "--out", raw])
        self.assertEqual((code, out.getvalue()), (0, 'PASS tap_label labels=["Demo", "Done", "Back"]\n'))
        booted.assert_called_once_with("SIM")
        self.assertNotIn(mock.call(0.4), sleep.call_args_list)  # "not booted" is not retried like a flaky read

    def test_sim_do_boots_when_a_later_step_finds_the_simulator_shut_down(self) -> None:
        # `terminate` on a shut-down simulator passes (it ignores errors); `launch` is the first to fail.
        state = {"booted": False}

        def simctl(arguments, check=True, **kwargs):
            if arguments[2] == "launch" and not state["booted"]:
                raise fast_ui.FastUIError("command failed (149) xcrun simctl launch: Unable to lookup in current state: Shutdown")
            return mock.Mock(returncode=0, stdout="", stderr="")
        out = io.StringIO()
        with tempfile.TemporaryDirectory() as raw, mock.patch.object(fast_ui, "ensure_device_hub"), \
                mock.patch.object(fast_ui, "ensure_booted", side_effect=lambda udid: state.update(booted=True)) as booted, \
                mock.patch.object(fast_ui, "command", side_effect=simctl), \
                mock.patch.object(fast_ui, "axe", side_effect=FakeAxe(self.A)), mock.patch.object(fast_ui.time, "sleep"), \
                contextlib.redirect_stdout(out):
            code = fast_ui.run_do(['[{"type":"terminate"},{"type":"launch"},{"type":"wait","label":"Go"}]',
                                   "--simulator", "SIM", "--app", "com.example.app", "--out", raw])
        self.assertEqual(code, 0, out.getvalue())
        booted.assert_called_once_with("SIM")

    def test_sim_do_lists_screenshots(self) -> None:
        code, out, _ = self.sim_do('{"type":"screenshot","name":"now.png"}', "--simulator", "SIM")
        self.assertEqual(code, 0)
        self.assertRegex(out, r"^PASS screenshot screenshot=file://.*/now\.png labels=")

    def test_map_error_keeps_the_run_and_warns(self) -> None:
        fast_ui.TRAIL.read(json.loads(self.A))
        stderr = io.StringIO()
        with mock.patch.object(fast_ui, "record", side_effect=OSError("disk full")) as record, \
                contextlib.redirect_stderr(stderr):
            fast_ui.finish_trail(build_only=False, current_step="03_tap_label")
        record.assert_called_once()
        self.assertEqual(stderr.getvalue(), "map=not-saved (disk full)\n")

    def test_build_only_prepare_and_fast_ui_map_0_record_nothing(self) -> None:
        with mock.patch.object(fast_ui, "record") as record:
            fast_ui.finish_trail(build_only=True, current_step="state_and_launch")
            fast_ui.finish_trail(build_only=False, current_step="prepare")
        record.assert_not_called()
        with mock.patch.dict(fast_ui.os.environ, {"FAST_UI_MAP": "0"}):
            self.assertIsNone(fast_ui.new_trail("com.example.app"))
        self.assertIsInstance(fast_ui.new_trail("com.example.app"), fast_ui_map.Trail)

    def test_a_bad_number_in_an_action_is_a_fail_line_not_a_traceback(self) -> None:
        with tempfile.TemporaryDirectory() as raw:
            flow = Path(raw) / "bad.json"
            flow.write_text(json.dumps({"version": 1, "name": "bad", "actions": [{"type": "edge_swipe", "edge": "left", "at": "middle"}],
                                        "app": {"bundle_id": "com.example.app", "prebuilt": True, "simulator": "SIM",
                                                "project_root": raw}}))
            err = io.StringIO()
            with mock.patch.object(fast_ui.sys, "argv", ["anytap simulator", str(flow)]), \
                    mock.patch.object(fast_ui, "prepare_app", return_value=(None, False)), \
                    mock.patch.object(fast_ui, "command"), mock.patch.object(fast_ui, "apply_ui_settings"), \
                    mock.patch.object(fast_ui, "set_preferences"), mock.patch.object(fast_ui, "reset_preferences"), \
                    mock.patch.object(fast_ui, "restore_ui_settings"), mock.patch.object(fast_ui, "record"), \
                    mock.patch.object(fast_ui, "axe", side_effect=FakeAxe(self.A)), \
                    contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(err):
                code = fast_ui.main()
        self.assertEqual(code, 1)
        self.assertIn("FAIL task=bad step=01_edge_swipe", err.getvalue())

    def test_bad_duo_variant_is_a_fail_line_not_a_traceback(self) -> None:
        with tempfile.TemporaryDirectory() as raw:
            flow = Path(raw) / "bad-duo.json"
            flow.write_text(json.dumps({
                "version": 1, "name": "bad-duo", "actions": [],
                "setup": {"duo_pose": "book", "duo_orientation": "portrait"},
                "app": {"bundle_id": "com.example.app", "prebuilt": True,
                        "simulator": "SIM", "project_root": raw},
            }))
            err = io.StringIO()
            with mock.patch.object(fast_ui.sys, "argv", ["anytap simulator", str(flow)]), \
                    contextlib.redirect_stderr(err):
                code = fast_ui.cli_main()
        self.assertEqual(code, 1)
        self.assertEqual(err.getvalue(),
                         "FAIL error=duo variant: book is a vertical fold and requires landscape orientation\n")

    def test_main_launches_target_before_applying_nondefault_duo_orientation(self) -> None:
        events: list[str] = []
        with tempfile.TemporaryDirectory() as raw:
            flow = Path(raw) / "duo.json"
            flow.write_text(json.dumps({
                "version": 1, "name": "duo", "actions": [],
                "setup": {"duo_pose": "closed", "duo_orientation": "landscape"},
                "app": {"bundle_id": "com.example.app", "prebuilt": True,
                        "simulator": "SIM", "project_root": raw},
            }))

            def command(arguments, **_kwargs):
                if arguments[:3] == ["xcrun", "simctl", "launch"]:
                    events.append("launch")
                return mock.Mock(stdout="", stderr="", returncode=0)

            with mock.patch.object(fast_ui.sys, "argv", ["anytap simulator", str(flow)]), \
                    mock.patch.object(fast_ui, "select_duo_toolchain"), \
                    mock.patch.object(fast_ui, "prepare_app", return_value=(None, False)), \
                    mock.patch.object(fast_ui, "command", side_effect=command), \
                    mock.patch.object(fast_ui, "apply_ui_settings"), \
                    mock.patch.object(fast_ui, "set_preferences"), \
                    mock.patch.object(fast_ui, "set_duo_pose",
                                      side_effect=lambda _udid, _pose, orientation:
                                      events.append(f"pose:{orientation}")), \
                    mock.patch.object(fast_ui, "teardown"), \
                    mock.patch.object(fast_ui, "axe", side_effect=FakeAxe(self.A)), \
                    mock.patch.object(fast_ui, "record"), \
                    contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(io.StringIO()):
                self.assertEqual(fast_ui.main(), 0)
        self.assertEqual(events, ["pose:None", "launch", "pose:landscape"])

    def test_main_records_the_map_even_when_the_teardown_fails(self) -> None:
        with tempfile.TemporaryDirectory() as raw:
            flow = Path(raw) / "home.json"
            flow.write_text(json.dumps({"version": 1, "name": "home", "actions": [{"type": "wait", "label": "Go"}],
                                        "app": {"bundle_id": "com.example.app", "prebuilt": True, "simulator": "SIM",
                                                "project_root": raw}}))
            with mock.patch.object(fast_ui.sys, "argv", ["anytap simulator", str(flow)]), \
                    mock.patch.object(fast_ui, "prepare_app", return_value=(None, False)), \
                    mock.patch.object(fast_ui, "command"), mock.patch.object(fast_ui, "apply_ui_settings"), \
                    mock.patch.object(fast_ui, "set_preferences"), mock.patch.object(fast_ui, "reset_preferences"), \
                    mock.patch.object(fast_ui, "teardown", side_effect=RuntimeError("simctl gone")), \
                    mock.patch.object(fast_ui, "axe", side_effect=FakeAxe(self.A)), \
                    mock.patch.object(fast_ui, "record") as record, contextlib.redirect_stdout(io.StringIO()):
                with self.assertRaisesRegex(RuntimeError, "simctl gone"):
                    fast_ui.main()
        trail, engine = record.call_args.args
        self.assertEqual(engine, "simulator")
        self.assertEqual([next(iter(entry)) for entry in trail], ["gesture", "screen"])

    def test_trail_costs_under_50_ms_on_a_large_screen(self) -> None:
        big = json.loads(sim_tree("Demo", *(button(f"Row {index}", 10 + index) for index in range(600))))
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        started = time.perf_counter()
        with mock.patch.dict(fast_ui.os.environ, {"FAST_UI_MAP_DIR": directory.name}):
            for _ in range(3):
                fast_ui.TRAIL.read(list(fast_ui.flatten(big)))
                fast_ui.TRAIL.gesture({"type": "tap_point", "x": 1, "y": 1})
            fast_ui.finish_trail(build_only=False, current_step="03_tap_point")
        self.assertLess(time.perf_counter() - started, 0.05)


TRACKING = "Allow “App” to track your activity across other companies’ apps and websites?"
NOTIFICATIONS = "“App” Would Like to Send You Notifications"
LOCATION = "Allow “App” to use your location?"
PROMPT_RULES = [
    {"title_contains": "notifications", "tap": "Allow"},
    {"title_contains": "track", "tap": "Ask App Not to Track"},
]


class PromptRuleTests(unittest.TestCase):
    def test_a_button_name_shared_by_two_prompts_follows_each_prompts_rule(self) -> None:
        tracking = fast_ui.prompt_target(prompt_sheet(TRACKING, "Ask App Not to Track", "Allow"), PROMPT_RULES)
        notifications = fast_ui.prompt_target(prompt_sheet(NOTIFICATIONS, "Don’t Allow", "Allow"), PROMPT_RULES)
        self.assertEqual(tracking["AXLabel"], "Ask App Not to Track")
        self.assertEqual(notifications["AXLabel"], "Allow")

    def test_a_bare_label_never_answers_a_prompt_a_rule_was_written_for(self) -> None:
        nodes = prompt_sheet(LOCATION, "Allow Once", "Allow While Using App", "Don’t Allow")
        entries = [{"title_contains": "Location", "tap": "Always Allow"}, "Don’t Allow"]
        self.assertIsNone(fast_ui.prompt_target(nodes, entries))

    def test_bare_labels_answer_in_the_order_they_are_declared(self) -> None:
        nodes = prompt_sheet(NOTIFICATIONS, "Don’t Allow", "Allow")
        self.assertEqual(fast_ui.prompt_target(nodes, ["Allow", "Don’t Allow"])["AXLabel"], "Allow")

    def test_wait_taps_the_rules_button_and_carries_on(self) -> None:
        sheet = prompt_sheet(TRACKING, "Ask App Not to Track", "Allow")
        home = [{"AXLabel": "Home", "type": "Button", "frame": {"x": 0, "y": 0, "width": 50, "height": 50}}]
        with mock.patch.object(fast_ui, "hierarchy", side_effect=[sheet, home]), \
                mock.patch.object(fast_ui, "tap_point") as tap, mock.patch.object(fast_ui.time, "sleep"):
            fast_ui.execute_action({"type": "wait", "label": "Home"}, "SIM", Path("/tmp"), 1, PROMPT_RULES)
        tap.assert_called_once_with("SIM", 187.5, 384.0, 0.08)


class GestureAndControlTests(unittest.TestCase):
    """The actions added for full UI tests; AXe and simctl are mocked."""

    APP = {"AXLabel": "App", "type": "Application", "frame": {"x": 0, "y": 0, "width": 400, "height": 800}}

    def run_action(self, action: dict, bundle_id: str = "com.x") -> dict | None:
        return fast_ui.execute_action(action, "SIM", Path("/tmp"), 1, [], {}, bundle_id)

    @staticmethod
    def node(**fields) -> dict:
        frame = fields.pop("frame", {"x": 0, "y": 100, "width": 100, "height": 40})
        return {"type": "Button", "frame": frame, **fields}

    def steps(self, axe_mock: mock.Mock) -> list[str]:
        """The --step values of every `axe batch` call, flattened."""
        found = []
        for call in axe_mock.call_args_list:
            arguments = list(call.args[1:])
            found += [arguments[i + 1] for i, value in enumerate(arguments) if value == "--step"]
        return found

    def test_long_press_holds_a_touch_on_the_selected_node(self) -> None:
        target = self.node(AXLabel="Hold")
        with mock.patch.object(fast_ui, "hierarchy", return_value=[target]), \
                mock.patch.object(fast_ui, "axe") as axe, mock.patch.object(fast_ui.time, "sleep"):
            self.run_action({"type": "long_press", "label": "Hold", "duration": 1.5})
        axe.assert_called_once_with("SIM", "touch", "-x", "50.00", "-y", "120.00", "--down", "--up", "--delay", "1.5")

    def test_double_tap_sends_both_taps_in_one_session(self) -> None:
        with mock.patch.object(fast_ui, "axe") as axe, mock.patch.object(fast_ui.time, "sleep"):
            self.run_action({"type": "double_tap", "x": 10, "y": 20})
        self.assertEqual(axe.call_count, 1)
        self.assertEqual(
            self.steps(axe), ["sleep 0.3", "tap -x 10.00 -y 20.00", "sleep 0.08", "tap -x 10.00 -y 20.00", "sleep 0.3"]
        )

    def test_drag_holds_then_moves_from_a_selector_to_a_point(self) -> None:
        source = self.node(AXUniqueId="card")
        with mock.patch.object(fast_ui, "hierarchy", return_value=[source]), \
                mock.patch.object(fast_ui, "axe") as axe, mock.patch.object(fast_ui.time, "sleep"):
            self.run_action({"type": "drag", "from": {"id": "card"}, "to": [300, 500], "hold": 0.7})
        self.assertEqual(self.steps(axe), [
            "touch -x 50.00 -y 120.00 --down", "sleep 0.7",
            "swipe --start-x 50.00 --start-y 120.00 --end-x 300.00 --end-y 500.00 --duration 0.8",
            "touch -x 300.00 -y 500.00 --up",
        ])

    def test_gesture_target_needs_a_point_or_selector(self) -> None:
        with self.assertRaisesRegex(fast_ui.FastUIError, "needs 'label', 'id' or x and y"):
            self.run_action({"type": "long_press"})

    def test_press_key_repeats_inside_one_batch_led_by_a_sleep(self) -> None:
        with mock.patch.object(fast_ui, "axe") as axe, mock.patch.object(fast_ui.time, "sleep"):
            self.run_action({"type": "press_key", "key": "Delete", "count": 2})
        self.assertEqual(self.steps(axe), ["sleep 0.3", "key 42", "sleep 0.05", "key 42", "sleep 0.05", "sleep 0.3"])
        with self.assertRaisesRegex(fast_ui.FastUIError, "must be one of"):
            self.run_action({"type": "press_key", "key": "f13"})

    def test_set_switch_taps_only_when_the_value_differs(self) -> None:
        off = self.node(AXLabel="Wi-Fi", type="CheckBox", AXValue=0, frame={"x": 0, "y": 100, "width": 300, "height": 40})
        on = {**off, "AXValue": 1}
        with mock.patch.object(fast_ui, "hierarchy", return_value=[on]), \
                mock.patch.object(fast_ui, "axe") as axe:
            self.assertEqual(self.run_action({"type": "set_switch", "label": "Wi-Fi", "on": True}), {"toggled": False})
        axe.assert_not_called()
        with mock.patch.object(fast_ui, "hierarchy", side_effect=[[off], [on]]), \
                mock.patch.object(fast_ui, "axe") as axe, mock.patch.object(fast_ui.time, "sleep"):
            self.assertEqual(self.run_action({"type": "set_switch", "label": "Wi-Fi", "on": True}), {"toggled": True})
        # A wide (SwiftUI row) switch is touched near its trailing edge, held long enough to flip.
        axe.assert_called_once_with("SIM", "touch", "-x", "264.00", "-y", "120.00", "--down", "--up", "--delay", "0.3")

    def test_set_slider_drags_the_thumb_when_axe_lands_on_another_step(self) -> None:
        def slider(value: str) -> dict:
            return self.node(type="Slider", AXUniqueId="size", AXValue=value,
                             frame={"x": 0, "y": 100, "width": 228, "height": 40})
        scroll_bar = self.node(type="Slider", AXLabel="Vertical scroll bar, 2 pages", AXValue="0%")
        trees = [[scroll_bar, slider("50%")], [slider("33%")], [slider("50%")]]
        with mock.patch.object(fast_ui, "hierarchy", side_effect=trees), \
                mock.patch.object(fast_ui, "axe") as axe, mock.patch.object(fast_ui.time, "sleep"):
            result = self.run_action({"type": "set_slider", "id": "size", "percent": 50})
        self.assertEqual(result, {"percent": 50.0})
        self.assertEqual(axe.call_args_list[0].args[1:4], ("slider", "--id", "size"))
        drag = axe.call_args_list[1].args
        self.assertEqual((drag[1], drag[3], drag[7]), ("drag", "80.00", "114.00"))

    def test_slider_percent_reads_uikit_and_swiftui_values(self) -> None:
        self.assertEqual(fast_ui.slider_percent({"AXValue": "50%"}), 50.0)
        self.assertEqual(fast_ui.slider_percent({"AXValue": 0.25}), 25.0)
        self.assertEqual(fast_ui.slider_percent({"AXValue": 0}), 0.0)
        self.assertIsNone(fast_ui.slider_percent({"AXValue": "3"}))

    def test_set_picker_steps_an_index_wheel_toward_the_index(self) -> None:
        def wheel(value: int) -> dict:
            return self.node(type="Slider", AXValue=value, frame={"x": 0, "y": 100, "width": 300, "height": 120})
        volume = self.node(type="Slider", AXValue=0.5)
        trees = [[volume, wheel(0)], [volume, wheel(1)], [volume, wheel(2)]]
        with mock.patch.object(fast_ui, "hierarchy", side_effect=trees), \
                mock.patch.object(fast_ui, "drag") as drag:
            self.assertEqual(self.run_action({"type": "set_picker", "index": 2}), {"steps": 2})
        self.assertEqual(drag.call_count, 2)
        start, end = drag.call_args.args[1:3]
        self.assertLess(end[1], start[1])  # finger up: the next row

    def test_assert_value_reads_numeric_zero_and_explains_a_miss(self) -> None:
        field = self.node(AXUniqueId="count", AXValue=0)
        with mock.patch.object(fast_ui, "hierarchy", return_value=[field]), mock.patch.object(fast_ui.time, "sleep"):
            self.run_action({"type": "assert_value", "id": "count", "equals": "0"})
            with self.assertRaisesRegex(fast_ui.FastUIError, "value is '0', expected '7'"):
                self.run_action({"type": "assert_value", "id": "count", "equals": "7", "timeout": 0.2})
            with self.assertRaisesRegex(fast_ui.FastUIError, "needs equals"):
                self.run_action({"type": "assert_value", "id": "count"})

    def test_assert_count_counts_each_box_once(self) -> None:
        row = self.node(AXLabel="Row 1", type="StaticText")
        nested = {**row}
        other = self.node(AXLabel="Row 2", type="StaticText", frame={"x": 0, "y": 200, "width": 100, "height": 40})
        with mock.patch.object(fast_ui, "hierarchy", return_value=[row, nested, other]), \
                mock.patch.object(fast_ui.time, "sleep"):
            self.assertEqual(self.run_action({"type": "assert_count", "label_contains": "Row", "count": 2}), {"count": 2})
            with self.assertRaisesRegex(fast_ui.FastUIError, "2 nodes matched, expected at least 3"):
                self.run_action({"type": "assert_count", "label_contains": "Row", "min": 3, "timeout": 0.2})

    def test_clear_finds_a_field_picked_by_its_old_text_again(self) -> None:
        full = self.node(type="TextField", AXValue="old@x.com")
        empty = {**full, "AXValue": "Email"}
        with mock.patch.object(fast_ui, "hierarchy", side_effect=[[full], [empty], [empty]]), \
                mock.patch.object(fast_ui, "tap_point"), mock.patch.object(fast_ui, "axe"), \
                mock.patch.object(fast_ui.time, "sleep"):
            self.run_action({"type": "clear_text", "value": "old@x.com", "element_type": "TextField"})

    def test_set_permission_needs_an_explicit_action(self) -> None:
        with self.assertRaisesRegex(fast_ui.FastUIError, "needs action"):
            self.run_action({"type": "set_permission", "service": "photos"})

    def test_assert_value_checks_the_top_left_match(self) -> None:
        lower = self.node(AXLabel="$5", type="StaticText", frame={"x": 0, "y": 500, "width": 50, "height": 20})
        upper = self.node(AXLabel="$9", type="StaticText", frame={"x": 0, "y": 80, "width": 50, "height": 20})
        with mock.patch.object(fast_ui, "hierarchy", return_value=[lower, upper]), mock.patch.object(fast_ui.time, "sleep"):
            self.run_action({"type": "assert_value", "label_contains": "$", "attribute": "label", "equals": "$9"})

    def test_enabled_selector_key(self) -> None:
        self.assertTrue(fast_ui.matches({"AXLabel": "Pay", "enabled": False}, {"label": "Pay", "enabled": False}))
        self.assertFalse(fast_ui.matches({"AXLabel": "Pay", "enabled": True}, {"label": "Pay", "enabled": False}))

    def test_swipe_on_an_element_drags_inside_its_frame(self) -> None:
        row = self.node(AXUniqueId="row", frame={"x": 0, "y": 100, "width": 400, "height": 50})
        with mock.patch.object(fast_ui, "hierarchy", return_value=[row]), \
                mock.patch.object(fast_ui, "drag") as drag, mock.patch.object(fast_ui, "swipe") as swipe:
            self.run_action({"type": "swipe", "id": "row", "direction": "left"})
        swipe.assert_not_called()
        self.assertEqual(drag.call_args.args[1:3], ([320.0, 125.0], [80.0, 125.0]))

    def test_back_drags_from_the_left_edge_of_the_application_frame(self) -> None:
        content = {"type": "Group", "frame": {"x": -16, "y": -1580, "width": 434, "height": 1858}}
        with mock.patch.object(fast_ui, "hierarchy", return_value=[content, self.APP]), \
                mock.patch.object(fast_ui, "drag") as drag:
            self.run_action({"type": "back"})
        self.assertEqual(drag.call_args.args[1:3], ([1.0, 400.0], [320.0, 400.0]))

    def test_simctl_backed_actions(self) -> None:
        with mock.patch.object(fast_ui, "command", return_value=mock.Mock(stdout="copied")) as cmd, \
                mock.patch.object(fast_ui, "simctl_with_input") as piped:
            self.run_action({"type": "set_permission", "service": "photos", "action": "grant"})
            self.run_action({"type": "set_location", "latitude": 10.5, "longitude": 106.7})
            self.run_action({"type": "status_bar", "time": "9:41", "battery_level": 100})
            self.run_action({"type": "push_notification", "title": "Hi", "body": "there"})
            self.run_action({"type": "set_clipboard", "text": "copied"})
        self.assertEqual(cmd.call_args_list[0].args[0], ["xcrun", "simctl", "privacy", "SIM", "grant", "photos", "com.x"])
        self.assertEqual(cmd.call_args_list[1].args[0], ["xcrun", "simctl", "location", "SIM", "set", "10.5,106.7"])
        self.assertEqual(
            cmd.call_args_list[2].args[0],
            ["xcrun", "simctl", "status_bar", "SIM", "override", "--time", "9:41", "--batteryLevel", "100"],
        )
        push_args, payload = piped.call_args_list[0].args
        self.assertEqual(push_args, ["xcrun", "simctl", "push", "SIM", "com.x", "-"])
        self.assertEqual(json.loads(payload), {"aps": {"alert": {"title": "Hi", "body": "there"}}})
        self.assertEqual(piped.call_args_list[1].args, (["xcrun", "simctl", "pbcopy", "SIM"], "copied"))

    def test_set_clipboard_fails_when_the_pasteboard_stays_empty(self) -> None:
        with mock.patch.object(fast_ui, "simctl_with_input"), \
                mock.patch.object(fast_ui, "command", return_value=mock.Mock(stdout="")), \
                mock.patch.object(fast_ui.time, "sleep"):
            with self.assertRaisesRegex(fast_ui.FastUIError, "did not reach"):
                self.run_action({"type": "set_clipboard", "text": "x", "timeout": 0})

    def test_assert_clipboard(self) -> None:
        with mock.patch.object(fast_ui, "command", return_value=mock.Mock(stdout="copied")), \
                mock.patch.object(fast_ui.time, "sleep"):
            self.run_action({"type": "assert_clipboard", "equals": "copied"})
            with self.assertRaisesRegex(fast_ui.FastUIError, "clipboard is 'copied'"):
                self.run_action({"type": "assert_clipboard", "contains": "other", "timeout": 0})
        # The pasteboard syncs after a moment: an empty first read is retried.
        reads = [mock.Mock(stdout=""), mock.Mock(stdout="copied")]
        with mock.patch.object(fast_ui, "command", side_effect=reads), mock.patch.object(fast_ui.time, "sleep"):
            self.run_action({"type": "assert_clipboard", "equals": "copied"})

    def test_press_button_maps_names_and_rejects_volume(self) -> None:
        with mock.patch.object(fast_ui, "axe") as axe, mock.patch.object(fast_ui.time, "sleep"):
            self.run_action({"type": "press_button", "button": "home"})
        axe.assert_called_once_with("SIM", "button", "home", "--duration", "0.3")
        with self.assertRaisesRegex(fast_ui.FastUIError, "volume buttons need a physical iPhone"):
            self.run_action({"type": "press_button", "button": "volume_up"})

    def test_multi_touch_actions_point_to_the_device_engine(self) -> None:
        for kind in ("pinch", "rotate_gesture", "two_finger_tap", "set_orientation"):
            with self.assertRaisesRegex(fast_ui.FastUIError, "anytap runner"):
                self.run_action({"type": kind})


class AbsenceTests(unittest.TestCase):
    def test_wait_absent_returns_once_selector_is_gone(self) -> None:
        polls = [[{"AXLabel": "Popup"}], [{"AXLabel": "Popup"}], [{"AXLabel": "Home"}]]
        with mock.patch.object(fast_ui, "hierarchy", side_effect=polls), \
                mock.patch.object(fast_ui.time, "sleep"):
            fast_ui.execute_action({"type": "wait_absent", "label": "Popup", "timeout": 5}, "SIM", Path("."), 1, [])

    def test_wait_absent_fails_when_selector_stays(self) -> None:
        with mock.patch.object(fast_ui, "hierarchy", return_value=[{"AXLabel": "Popup"}]), \
                mock.patch.object(fast_ui.time, "sleep"):
            with self.assertRaises(fast_ui.FastUIError) as caught:
                fast_ui.wait_absent("SIM", {"label": "Popup"}, 0.01, [])
        self.assertIn("still on screen", str(caught.exception))

    def test_assert_absent_fails_the_moment_selector_appears(self) -> None:
        polls = [[{"AXLabel": "Home"}], [{"AXLabel": "Home"}, {"AXLabel": "Popup"}]]
        with mock.patch.object(fast_ui, "hierarchy", side_effect=polls), \
                mock.patch.object(fast_ui.time, "sleep"):
            with self.assertRaises(fast_ui.FastUIError) as caught:
                fast_ui.assert_absent("SIM", {"label": "Popup"}, 5, [])
        self.assertIn("appeared while asserting absence", str(caught.exception))
        self.assertIn("Popup", str(caught.exception))

    def test_assert_absent_passes_when_selector_never_shows(self) -> None:
        with mock.patch.object(fast_ui, "hierarchy", return_value=[{"AXLabel": "Home"}]), \
                mock.patch.object(fast_ui.time, "sleep"):
            fast_ui.assert_absent("SIM", {"label": "Popup"}, 0.01, [])


class MotionTests(unittest.TestCase):
    def test_engine_imports_without_pillow(self) -> None:
        import subprocess
        code = "import sys; sys.modules['PIL'] = None; import fast_ui; print('ok')"
        out = subprocess.run(
            [sys.executable, "-c", code], cwd=str(Path(fast_ui.__file__).parent), capture_output=True, text=True
        )
        self.assertEqual(out.stdout.strip(), "ok", out.stderr[-300:])

    @unittest.skipUnless(HAVE_PILLOW, "Pillow not installed")
    def test_motion_ratio_counts_changed_pixels(self) -> None:
        from PIL import Image
        with tempfile.TemporaryDirectory() as raw:
            tmp = Path(raw)
            a = Image.new("RGB", (100, 100), (0, 0, 0))
            b = a.copy()
            for x in range(50):
                for y in range(100):
                    b.putpixel((x, y), (255, 255, 255))
            a.save(tmp / "a.png")
            b.save(tmp / "b.png")
            ratio = fast_ui.motion_ratio(tmp / "a.png", tmp / "b.png", [0, 0, 1, 1], 12)
        self.assertAlmostEqual(ratio, 0.5)


class LifecycleTests(unittest.TestCase):
    def test_two_worktrees_share_the_git_common_dir_cache_key(self) -> None:
        with tempfile.TemporaryDirectory() as raw:
            root = Path(raw)
            common = root / "repo/.git"
            common.mkdir(parents=True)
            first = root / "worktree-a"
            second = root / "worktree-b"
            first.mkdir()
            second.mkdir()
            self.assertEqual(
                fast_ui.repo_cache_key(first, common),
                fast_ui.repo_cache_key(second, common),
            )
            with mock.patch.dict(fast_ui.os.environ, {"ANYTAP_DERIVED_DATA_ROOT": str(root / "cache")}):
                self.assertEqual(
                    fast_ui.shared_derived_data(first, common)[0],
                    fast_ui.shared_derived_data(second, common)[0],
                )
            self.assertTrue(fast_ui.repo_cache_key(first, common).startswith("repo-"))

    def test_derived_data_root_env_override(self) -> None:
        with tempfile.TemporaryDirectory() as raw:
            root = Path(raw)
            project = root / "repo"
            common = project / ".git"
            common.mkdir(parents=True)
            override = root / "custom-dd"
            with mock.patch.dict(fast_ui.os.environ, {"ANYTAP_DERIVED_DATA_ROOT": str(override)}):
                derived_data, found_common = fast_ui.shared_derived_data(project, common)
            self.assertEqual(derived_data.parent, override.resolve())
            self.assertEqual(found_common, common.resolve())

    def test_legacy_build_paths_move_to_shared_cache_without_creating_old_data(self) -> None:
        with tempfile.TemporaryDirectory() as raw:
            root = Path(raw)
            project = root / "repo"
            common = project / ".git"
            common.mkdir(parents=True)
            old = project / "build/fast-ui-dd"
            relative_app = Path("Build/Products/Debug-iphonesimulator/App.app")
            spec = {
                "project_root": str(project),
                "derived_data": str(old),
                "app_path": str(old / relative_app),
                "bundle_id": "com.example.app",
            }
            with mock.patch.object(fast_ui, "git_common_dir", return_value=common), \
                    mock.patch.dict(fast_ui.os.environ, {"ANYTAP_DERIVED_DATA_ROOT": str(root / "cache")}), \
                    contextlib.redirect_stderr(io.StringIO()) as stderr:
                derived_data, app_path, found_common = fast_ui.build_locations(spec, root)
            self.assertEqual(app_path, derived_data / relative_app)
            self.assertEqual(found_common, common.resolve())
            self.assertFalse(old.exists())
            self.assertIn("remove derived_data/app_path", stderr.getvalue())

    def test_default_cache_finds_the_built_app_by_bundle_id(self) -> None:
        with tempfile.TemporaryDirectory() as raw:
            root = Path(raw)
            app = root / "dd/Build/Products/Debug-iphonesimulator/App.app"
            app.mkdir(parents=True)
            with (app / "Info.plist").open("wb") as stream:
                plistlib.dump({"CFBundleIdentifier": "com.example.app"}, stream)
            self.assertEqual(
                fast_ui.find_built_app(root / "dd", "com.example.app", "Debug"), app
            )

    def test_explicit_derived_data_override_does_not_need_git(self) -> None:
        with tempfile.TemporaryDirectory() as raw:
            root = Path(raw)
            custom = root / "custom-dd"
            with mock.patch.object(fast_ui, "git_common_dir") as common:
                derived_data, app_path, found_common = fast_ui.build_locations(
                    {"project_root": str(root / "repo"), "derived_data": str(custom)}, root
                )
            common.assert_not_called()
            self.assertEqual(derived_data, custom.resolve())
            self.assertIsNone(app_path)
            self.assertIsNone(found_common)

    def test_duo_name_selects_xcode_27_1_toolchain(self) -> None:
        with tempfile.TemporaryDirectory() as raw:
            xcode = Path(raw) / "Xcode 27.1.app"
            (xcode / "Contents/Developer").mkdir(parents=True)
            with mock.patch.dict(fast_ui.os.environ, {"DUO_XCODE": str(xcode)}, clear=False):
                fast_ui.os.environ.pop("DEVELOPER_DIR", None)
                fast_ui.select_duo_toolchain("iPhone Duo")
                self.assertEqual(fast_ui.os.environ["DEVELOPER_DIR"], str(xcode / "Contents/Developer"))
                fast_ui.os.environ.pop("DEVELOPER_DIR", None)

    def test_resolve_simulator_accepts_udid_or_unique_name_and_prefers_booted(self) -> None:
        first = "11111111-1111-1111-1111-111111111111"
        second = "22222222-2222-2222-2222-222222222222"
        payload = {"devices": {"runtime": [
            {"name": "iPhone Duo", "udid": first, "state": "Shutdown", "isAvailable": True},
            {"name": "iPhone Duo", "udid": second, "state": "Booted", "isAvailable": True},
        ]}}
        with mock.patch.object(fast_ui, "command", return_value=mock.Mock(stdout=json.dumps(payload))):
            self.assertEqual(fast_ui.resolve_simulator("iPhone Duo"), second)
        self.assertEqual(fast_ui.resolve_simulator(first), first)

    def test_simulator_list_timeout_has_a_clear_error(self) -> None:
        with mock.patch.object(fast_ui, "command", side_effect=subprocess.TimeoutExpired("simctl", 30)) as command:
            with self.assertRaisesRegex(fast_ui.FastUIError, "timed out after 30s.*Device Hub"):
                fast_ui.resolve_simulator("iPhone Duo")
        self.assertEqual(command.call_args.kwargs["timeout"], 30)

    def test_ensure_booted_starts_a_shutdown_simulator(self) -> None:
        with mock.patch.object(fast_ui, "command") as command, mock.patch.object(fast_ui, "ensure_device_hub"):
            fast_ui.ensure_booted("SIM")
        self.assertEqual(command.call_args_list[0].args[0], ["xcrun", "simctl", "boot", "SIM"])
        self.assertEqual(command.call_args_list[1].args[0], ["xcrun", "simctl", "bootstatus", "SIM", "-b"])

    def test_build_if_needed_boots_simulator_before_building(self) -> None:
        with tempfile.TemporaryDirectory() as raw:
            tmp = Path(raw)
            spec = app_spec(tmp, "SIM-A")
            order: list[str] = []
            with mock.patch.object(fast_ui, "ensure_booted", side_effect=lambda udid: order.append("boot")), \
                    mock.patch.object(fast_ui, "command", side_effect=lambda *a, **k: order.append("xcodebuild") or mock.Mock(returncode=1, stdout="", stderr="x")):
                with self.assertRaises(fast_ui.FastUIError):
                    fast_ui.prepare_app(spec, tmp, "SIM-A", reuse_app=False)
        self.assertEqual(order[:2], ["boot", "xcodebuild"])

    def prepare_with_cached_app(self, tmp: Path, spec: dict) -> tuple[bool, list[str]]:
        (tmp / "App.app").mkdir()
        fast_ui.write_build_fingerprint(tmp / "dd" / ".fastui-build-state.json", fast_ui.build_fingerprint(spec, tmp))
        calls: list[str] = []
        with mock.patch.object(fast_ui, "ensure_booted"), mock.patch.object(fast_ui, "verify_app"), \
                mock.patch.object(fast_ui, "command", side_effect=lambda args, **_: calls.append(args[0]) or mock.Mock(returncode=0, stdout="", stderr="")):
            _, built = fast_ui.prepare_app(spec, tmp, "SIM-A", reuse_app=False)
        return built, calls

    def test_unchanged_inputs_reuse_the_cached_app(self) -> None:
        with tempfile.TemporaryDirectory() as raw:
            tmp = Path(raw)
            built, calls = self.prepare_with_cached_app(tmp, app_spec(tmp, "SIM-A"))
        self.assertFalse(built)
        self.assertNotIn("xcodebuild", calls)

    def test_missing_build_inputs_never_reuse_the_cached_app(self) -> None:
        with tempfile.TemporaryDirectory() as raw:
            tmp = Path(raw)
            spec = app_spec(tmp, "SIM-A")
            del spec["build_inputs"]
            built, calls = self.prepare_with_cached_app(tmp, spec)
        self.assertTrue(built)
        self.assertIn("xcodebuild", calls)

    def device_hub_calls(self, tmp: Path, running: bool) -> list[list[str]]:
        calls: list[list[str]] = []

        def fake(args: list[str], **_: object) -> mock.Mock:
            calls.append(args)
            return mock.Mock(returncode=0 if running or args[0] != "pgrep" else 1, stdout="", stderr="")

        self.addCleanup(setattr, fast_ui, "TAP_SETTLE", 0.0)
        with mock.patch.dict(fast_ui.os.environ, {"DEVELOPER_DIR": str(tmp / "Contents" / "Developer")}), \
                mock.patch.object(fast_ui, "command", side_effect=fake):
            fast_ui.ensure_device_hub("SIM-A")
        return calls

    def test_device_hub_is_opened_when_xcode_ships_it_and_it_is_not_running(self) -> None:
        with tempfile.TemporaryDirectory() as raw:
            tmp = Path(raw)
            (tmp / "Contents" / "Applications" / "DeviceHub.app").mkdir(parents=True)
            calls = self.device_hub_calls(tmp, running=False)
        self.assertIn("open", [args[0] for args in calls])

    def test_device_hub_is_left_alone_when_running_or_absent(self) -> None:
        with tempfile.TemporaryDirectory() as raw:
            tmp = Path(raw)
            self.assertEqual(self.device_hub_calls(tmp, running=False), [])
            self.assertEqual(fast_ui.TAP_SETTLE, 0.0)
            (tmp / "Contents" / "Applications" / "DeviceHub.app").mkdir(parents=True)
            calls = self.device_hub_calls(tmp, running=True)
        self.assertNotIn("open", [args[0] for args in calls])

    def test_taps_linger_under_device_hub(self) -> None:
        with tempfile.TemporaryDirectory() as raw:
            tmp = Path(raw)
            (tmp / "Contents" / "Applications" / "DeviceHub.app").mkdir(parents=True)
            self.device_hub_calls(tmp, running=True)
        with mock.patch.object(fast_ui, "axe") as axe:
            fast_ui.tap_point("SIM-A", 10, 20, 0.08)
        self.assertEqual(axe.call_args.args[-1], str(fast_ui.DEVICE_HUB_TAP_SETTLE))

    def test_prebuilt_app_skips_build_and_derived_data(self) -> None:
        with mock.patch.object(fast_ui, "ensure_booted"), mock.patch.object(fast_ui, "build_if_needed") as build:
            app_path, built = fast_ui.prepare_app(
                {"bundle_id": "com.apple.Preferences", "prebuilt": True}, Path("/tmp"), "SIM", False
            )
        build.assert_not_called()
        self.assertIsNone(app_path)
        self.assertFalse(built)

    def test_build_only_flag_parses(self) -> None:
        with mock.patch.object(sys, "argv", ["fast_ui.py", "flow.json", "--build-only"]):
            args = fast_ui.parse_arguments()
        self.assertTrue(args.build_only)


class RecordingTests(unittest.TestCase):
    def test_recorder_starts_simctl_and_finalizes_on_stop(self) -> None:
        with tempfile.TemporaryDirectory() as raw, \
                mock.patch.object(fast_ui.subprocess, "Popen") as popen, \
                mock.patch.object(fast_ui, "stop_stale_recorder"), \
                mock.patch.object(fast_ui.time, "sleep"):
            video = Path(raw) / "run.mp4"
            popen.return_value.wait.return_value = 0
            recorder = fast_ui.Recorder("SIM", video)
            recorder.start()
            video.write_bytes(b"x" * 200_000)
            recorder.stop()
        args = popen.call_args.args[0]
        self.assertEqual(args[:5], ["xcrun", "simctl", "io", "SIM", "recordVideo"])
        popen.return_value.send_signal.assert_called_once()

    def test_duo_recorder_targets_the_pose_display(self) -> None:
        with tempfile.TemporaryDirectory() as raw, \
                mock.patch.object(fast_ui.subprocess, "Popen") as popen, \
                mock.patch.object(fast_ui, "duo_display_uuid", return_value="DISPLAY"), \
                mock.patch.object(fast_ui, "stop_stale_recorder"), \
                mock.patch.object(fast_ui.time, "sleep"):
            recorder = fast_ui.Recorder("SIM", Path(raw) / "run.mp4", "inner")
            recorder.start()
        self.assertIn("--display=DISPLAY", popen.call_args.args[0])

    def test_publish_video_keeps_only_final_on_pass(self) -> None:
        with tempfile.TemporaryDirectory() as raw:
            task_dir = Path(raw) / "task"
            old_run = task_dir / "20260101-000000-x-1"
            old_run.mkdir(parents=True)
            (old_run / "run.mp4").write_bytes(b"old")
            (task_dir / "final.mp4").write_bytes(b"older-final")
            new_run = task_dir / "20260102-000000-x-2"
            new_run.mkdir()
            (new_run / "run.mp4").write_bytes(b"new")
            final = fast_ui.publish_video(task_dir, new_run / "run.mp4", passed=True)
            self.assertEqual(final, task_dir / "final.mp4")
            self.assertEqual(final.read_bytes(), b"new")
            self.assertFalse((old_run / "run.mp4").exists())
            self.assertFalse((new_run / "run.mp4").exists())

    def test_publish_video_names_final_after_session(self) -> None:
        with tempfile.TemporaryDirectory() as raw:
            task = Path(raw)
            run = task / "run-1"; run.mkdir()
            (run / "run.mp4").write_bytes(b"x")
            final = fast_ui.publish_video(task, run / "run.mp4", passed=True, session="qa-1")
            self.assertEqual(final, task / "final-qa-1.mp4")
            self.assertTrue(final.exists())

    def test_publish_video_keeps_failure_video_and_previous_final(self) -> None:
        with tempfile.TemporaryDirectory() as raw:
            task_dir = Path(raw) / "task"
            run = task_dir / "20260102-000000-x-2"
            run.mkdir(parents=True)
            (task_dir / "final.mp4").write_bytes(b"final")
            (run / "run.mp4").write_bytes(b"fail")
            result = fast_ui.publish_video(task_dir, run / "run.mp4", passed=False)
            self.assertEqual(result, run / "run.mp4")
            self.assertEqual((task_dir / "final.mp4").read_bytes(), b"final")

    def test_record_flag_parses(self) -> None:
        with mock.patch.object(sys, "argv", ["fast_ui.py", "flow.json", "--record"]):
            self.assertTrue(fast_ui.parse_arguments().record)


class PruneTests(unittest.TestCase):
    def test_prune_removes_runs_and_finals_older_than_keep_days(self) -> None:
        import os, time as _time
        with tempfile.TemporaryDirectory() as raw:
            root = Path(raw)
            old_run = root / "task-a" / "20260101-000000-SIM-1"
            new_run = root / "task-a" / "20260908-000000-SIM-2"
            old_final = root / "task-b" / "final.mp4"
            for d in (old_run, new_run, old_final.parent):
                d.mkdir(parents=True, exist_ok=True)
            (old_run / "metrics.json").write_text("{}")
            (new_run / "metrics.json").write_text("{}")
            old_final.write_bytes(b"v")
            stale = _time.time() - 4 * 86400
            os.utime(old_run, (stale, stale))
            os.utime(old_final, (stale, stale))
            removed = fast_ui.prune_artifacts(root, keep_days=3)
            self.assertFalse(old_run.exists())
            self.assertFalse(old_final.exists())
            self.assertFalse(old_final.parent.exists())
            self.assertTrue(new_run.exists())
            self.assertEqual(removed, 2)


class ReportTests(unittest.TestCase):
    def test_report_uses_latest_attempt_per_cell_and_counts_attempts(self) -> None:
        sys.path.insert(0, str(Path(__file__).resolve().parent))
        import fast_ui_report
        with tempfile.TemporaryDirectory() as raw:
            root = Path(raw)
            def write(task, stamp, sim, status, extra=None):
                d = root / task / f"{stamp}-{sim}-1"
                d.mkdir(parents=True)
                (d / "metrics.json").write_text(json.dumps({
                    "task": task, "simulator": sim, "session": "s1",
                    "status": status, "total_seconds": 10.0, "step": "02_wait", **(extra or {}),
                }))
            write("a", "20260101-000001", "SIM1XXXX", "fail")
            write("a", "20260101-000002", "SIM1XXXX", "pass", {"video": "/v/final.mp4"})
            write("a", "20260101-000001", "SIM2XXXX", "fail", {"error": "boom"})
            runs = fast_ui_report.load_runs(root, "s1", "")
            cells = fast_ui_report.latest_per_cell(runs)
            text = fast_ui_report.render(cells, {("a", "SIM1XXXX"): 2, ("a", "SIM2XXXX"): 1})
        self.assertIn("PASS 10s ×2", text)
        self.assertIn("FAIL 10s @02_wait", text)
        self.assertIn("boom", text)
        self.assertIn("/v/final.mp4", text)
        self.assertIn("1/2 PASS", text)


class UIVariantTests(unittest.TestCase):
    def test_cli_overrides_setup_and_names_variant(self) -> None:
        setup = {"appearance": "light", "content_size": "large"}
        variant = fast_ui.ui_variant(setup, "dark", "extra-extra-large")
        self.assertEqual(variant, {"appearance": "dark", "content_size": "extra-extra-large"})
        self.assertEqual(fast_ui.variant_name("home", variant), "home@dark@xxl")
        self.assertEqual(fast_ui.variant_name("home", {}), "home")
        self.assertEqual(
            fast_ui.variant_name("home", fast_ui.ui_variant({"content_size": "accessibility-extra-large"}, None, None)),
            "home@ax-xl",
        )
        duo = fast_ui.ui_variant({"duo_pose": "book"}, None, None, "tabletop")
        self.assertEqual(fast_ui.variant_name("home", duo), "home@duo-tabletop")
        rotated = fast_ui.ui_variant(
            {"duo_pose": "closed", "duo_orientation": "landscape"}, None, None
        )
        self.assertEqual(fast_ui.variant_name("home", rotated), "home@duo-closed-landscape")
        explicit_default = fast_ui.ui_variant(
            {"duo_pose": "closed", "duo_orientation": "portrait"}, None, None
        )
        self.assertEqual(fast_ui.variant_name("home", explicit_default), "home@duo-closed")

    def test_unknown_setting_fails_closed(self) -> None:
        with self.assertRaises(fast_ui.FastUIError):
            fast_ui.ui_variant({"content_size": "huge"}, None, None)
        with self.assertRaisesRegex(fast_ui.FastUIError, "duo_orientation requires"):
            fast_ui.ui_variant({"duo_orientation": "landscape"}, None, None)
        with self.assertRaisesRegex(fast_ui.FastUIError, "book is a vertical fold"):
            fast_ui.ui_variant({"duo_pose": "book", "duo_orientation": "portrait"}, None, None)

    def test_apply_records_previous_and_restore_puts_it_back(self) -> None:
        current = {"appearance": "light", "content_size": "extra-extra-large"}
        calls: list[list[str]] = []

        def fake_command(args, check=True, timeout=None):
            calls.append(args)
            key = args[4]
            if len(args) == 5:
                return mock.Mock(stdout=current[key] + "\n", returncode=0)
            current[key] = args[5]
            return mock.Mock(stdout="", returncode=0)

        previous: dict[str, str] = {}
        with mock.patch.object(fast_ui, "command", side_effect=fake_command):
            fast_ui.apply_ui_settings("SIM", {"appearance": "dark", "content_size": "extra-extra-large"}, previous)
            self.assertEqual(current, {"appearance": "dark", "content_size": "extra-extra-large"})
            self.assertEqual(previous, {"appearance": "light"})
            fast_ui.restore_ui_settings("SIM", previous)
        self.assertEqual(current["appearance"], "light")
        self.assertNotIn(["xcrun", "simctl", "ui", "SIM", "content_size", "extra-extra-large"], calls)

    def test_apply_keeps_previous_when_second_setting_fails(self) -> None:
        def fake_command(args, check=True, timeout=None):
            if len(args) == 5:
                return mock.Mock(stdout="light\n" if args[4] == "appearance" else "large\n", returncode=0)
            if args[4] == "content_size":
                raise fast_ui.FastUIError("boom")
            return mock.Mock(stdout="", returncode=0)

        previous: dict[str, str] = {}
        with mock.patch.object(fast_ui, "command", side_effect=fake_command):
            with self.assertRaises(fast_ui.FastUIError):
                fast_ui.apply_ui_settings("SIM", {"appearance": "dark", "content_size": "small"}, previous)
        self.assertEqual(previous, {"appearance": "light", "content_size": "large"})

    def test_variant_flags_parse(self) -> None:
        with mock.patch.object(sys, "argv", ["fast_ui.py", "flow.json", "--appearance", "dark", "--content-size", "accessibility-large", "--duo-pose", "open", "--duo-orientation", "portrait"]):
            args = fast_ui.parse_arguments()
        self.assertEqual((args.appearance, args.content_size), ("dark", "accessibility-large"))
        self.assertEqual((args.duo_pose, args.duo_orientation), ("open", "portrait"))


class DuoTests(unittest.TestCase):
    ENUMERATE = """Port:\n    UUID: AAAAAAAA-AAAA-AAAA-AAAA-AAAAAAAAAAAA\n    Default width: 1398\nPort:\n    UUID: BBBBBBBB-BBBB-BBBB-BBBB-BBBBBBBBBBBB\n    Default width: 2007\n"""

    def tearDown(self) -> None:
        fast_ui.clear_duo_display("SIM")
        fast_ui.ACTIVE_DUO_DISPLAY.clear()

    def test_display_uuid_and_screenshot_target_framebuffer(self) -> None:
        calls: list[list[str]] = []
        def fake(args, **kwargs):
            calls.append(args)
            return mock.Mock(stdout=self.ENUMERATE, returncode=0)
        with mock.patch.object(fast_ui, "command", side_effect=fake):
            self.assertEqual(fast_ui.duo_display_uuid("SIM", "inner"), "BBBBBBBB-BBBB-BBBB-BBBB-BBBBBBBBBBBB")
            fast_ui.screenshot("SIM", Path("shot.png"), "outer")
        self.assertIn("--display=AAAAAAAA-AAAA-AAAA-AAAA-AAAAAAAAAAAA", calls[-1])

    def test_pose_maps_closed_to_outer_and_folded_states_to_inner(self) -> None:
        clicked: list[str] = []
        orientations = {"outer": False, "inner": True}

        def click(_udid, value):
            clicked.append(value)
            if value == "rotate":
                orientations["inner"] = not orientations["inner"]

        with mock.patch.object(fast_ui, "simulator_name", return_value="iPhone Duo"), \
                mock.patch.object(fast_ui, "click_duo_button", side_effect=click), \
                mock.patch.object(fast_ui, "duo_display_is_landscape",
                                  side_effect=lambda _u, display: orientations[display]):
            self.assertEqual(fast_ui.set_duo_pose("SIM", "closed"), "outer")
            self.assertEqual(fast_ui.set_duo_pose("SIM", "book"), "inner")
            self.assertEqual(fast_ui.set_duo_pose("SIM", "tabletop"), "inner")
        self.assertEqual(clicked, ["closed", "open", "book", "open", "rotate", "book"])

    def test_requested_orientation_uses_png_dimensions_and_device_hub_rotate(self) -> None:
        clicked: list[str] = []
        landscape = False

        def click(_udid, button):
            nonlocal landscape
            clicked.append(button)
            if button == "rotate":
                landscape = not landscape

        def capture(_udid, path, _display):
            width, height = (2796, 1398) if landscape else (1398, 2796)
            path.write_bytes(
                b"\x89PNG\r\n\x1a\n" + b"\x00\x00\x00\rIHDR"
                + width.to_bytes(4, "big") + height.to_bytes(4, "big")
            )

        with mock.patch.object(fast_ui, "simulator_name", return_value="iPhone Duo"), \
             mock.patch.object(fast_ui, "click_duo_button", side_effect=click), \
             mock.patch.object(fast_ui, "screenshot", side_effect=capture):
            self.assertEqual(fast_ui.set_duo_pose("SIM", "closed", "landscape"), "outer")
        self.assertEqual(clicked, ["closed", "rotate"])

    def test_requested_orientation_fails_after_three_rotate_clicks(self) -> None:
        clicked: list[str] = []
        with mock.patch.object(fast_ui, "simulator_name", return_value="iPhone Duo"), \
             mock.patch.object(fast_ui, "click_duo_button",
                               side_effect=lambda _u, value: clicked.append(value)), \
             mock.patch.object(fast_ui, "duo_display_is_landscape", return_value=False):
            with self.assertRaisesRegex(fast_ui.FastUIError, "after 3 Device Hub rotate clicks"):
                fast_ui.set_duo_pose("SIM", "closed", "landscape")
        self.assertEqual(clicked, ["closed", "rotate", "rotate", "rotate"])

    def test_duo_action_persists_display_for_screenshot_in_next_do_process(self) -> None:
        calls: list[list[str]] = []

        def fake_command(args, **kwargs):
            calls.append(args)
            stdout = self.ENUMERATE if args[:5] == ["xcrun", "simctl", "io", "SIM", "enumerate"] else ""
            return mock.Mock(stdout=stdout, stderr="", returncode=0)

        tree = sim_tree("Demo", button("Ready"))
        with tempfile.TemporaryDirectory() as raw, \
                mock.patch.object(fast_ui, "LOCK_DIR", Path(raw) / "locks"), \
                mock.patch.object(fast_ui, "select_duo_toolchain"), \
                mock.patch.object(fast_ui, "command", side_effect=fake_command), \
                mock.patch.object(fast_ui, "ensure_device_hub"), \
                mock.patch.object(fast_ui, "simulator_name", return_value="iPhone Duo"), \
                mock.patch.object(fast_ui, "click_duo_button"), \
                mock.patch.object(fast_ui, "duo_display_is_landscape", return_value=False), \
                mock.patch.object(fast_ui, "axe", side_effect=FakeAxe(tree)), \
                mock.patch.object(fast_ui.time, "sleep"), \
                contextlib.redirect_stdout(io.StringIO()):
            out = Path(raw) / "out"
            self.assertEqual(fast_ui.run_do([
                '{"type":"duo","pose":"closed"}', "--simulator", "SIM", "--out", str(out)
            ]), 0)
            # A new CLI process starts with an empty module-level dictionary.
            fast_ui.ACTIVE_DUO_DISPLAY.clear()
            self.assertEqual(fast_ui.run_do([
                '{"type":"screenshot","name":"outer.png","stable":false}',
                "--simulator", "SIM", "--out", str(out),
            ]), 0)

        screenshot_call = next(call for call in calls if "screenshot" in call)
        self.assertIn("--display=AAAAAAAA-AAAA-AAAA-AAAA-AAAAAAAAAAAA", screenshot_call)

    def test_recorder_reads_persisted_display(self) -> None:
        with tempfile.TemporaryDirectory() as raw, \
                mock.patch.object(fast_ui, "LOCK_DIR", Path(raw) / "locks"), \
                mock.patch.object(fast_ui, "command"), \
                mock.patch.object(fast_ui, "duo_display_uuid", return_value="INNER") as display_uuid, \
                mock.patch.object(fast_ui.subprocess, "Popen") as popen, \
                mock.patch.object(fast_ui.time, "sleep"):
            fast_ui.persist_duo_display("SIM", "inner")
            fast_ui.ACTIVE_DUO_DISPLAY.clear()
            fast_ui.Recorder("SIM", Path(raw) / "run.mp4").start()
        display_uuid.assert_called_once_with("SIM", "inner")
        self.assertIn("--display=INNER", popen.call_args.args[0])

    def test_duo_action_reports_pose_and_display(self) -> None:
        with mock.patch.object(fast_ui, "set_duo_pose", return_value="inner") as pose:
            result = fast_ui.run_action(
                {"type": "duo", "pose": "open", "orientation": "portrait"},
                "SIM", Path("/tmp"), 2, [],
            )
        pose.assert_called_once_with("SIM", "open", "portrait")
        self.assertEqual(result, {"pose": "open", "orientation": "portrait", "display": "inner"})


class StepLabelTests(unittest.TestCase):
    def test_step_labels_poll_hierarchy_once(self) -> None:
        nodes = [{"AXLabel": "Title", "frame": {"x": 0, "y": 10}}, {"AXLabel": "12:00", "frame": {"x": 0, "y": 0}}]
        with mock.patch.object(fast_ui, "hierarchy", return_value=nodes) as poll:
            entry = fast_ui.step_labels("SIM", "01_tap_label", 3.456, None)
        poll.assert_called_once()
        self.assertEqual(entry, {"step": "01_tap_label", "at": 3.46, "labels": ["Title"]})

    def test_step_labels_reuse_dump_and_survive_axe_failure(self) -> None:
        with mock.patch.object(fast_ui, "hierarchy") as poll:
            entry = fast_ui.step_labels("SIM", "02_dump", 1.0, {"labels": ["A"]})
        poll.assert_not_called()
        self.assertEqual(entry["labels"], ["A"])
        with mock.patch.object(fast_ui, "hierarchy", side_effect=fast_ui.FastUIError("x")):
            self.assertEqual(fast_ui.step_labels("SIM", "03_wait", 1.0, None)["labels"], [])


class AxeErrorTests(unittest.TestCase):
    def test_local_axe_is_preferred_and_path_is_the_fallback(self) -> None:
        with tempfile.TemporaryDirectory() as raw:
            home = Path(raw)
            local = home / "axe"
            local.write_text("#!/bin/sh\n")
            local.chmod(0o755)
            with mock.patch.dict(fast_ui.os.environ, {"ANYTAP_AXE_DIR": raw}), \
                    mock.patch.object(fast_ui, "command", return_value=mock.Mock(returncode=0)) as command:
                fast_ui.axe("SIM", "describe-ui")
            self.assertEqual(command.call_args.args[0][0], str(local))
            local.unlink()
            with mock.patch.dict(fast_ui.os.environ, {"ANYTAP_AXE_DIR": raw}), \
                    mock.patch.object(fast_ui, "command", return_value=mock.Mock(returncode=0)) as command:
                fast_ui.axe("SIM", "describe-ui")
            self.assertEqual(command.call_args.args[0][0], "axe")

    def test_local_baguette_is_preferred_and_path_is_the_fallback(self) -> None:
        with tempfile.TemporaryDirectory() as raw:
            home = Path(raw)
            local = home / "baguette"
            local.write_text("#!/bin/sh\n")
            local.chmod(0o755)
            with mock.patch.dict(fast_ui.os.environ, {"ANYTAP_BAGUETTE_DIR": raw}):
                self.assertEqual(fast_ui.baguette_executable(), str(local.resolve()))
            local.unlink()
            wrapper = home / "bin/baguette"
            wrapper.parent.mkdir()
            wrapper.write_text("#!/bin/sh\n")
            wrapper.chmod(0o755)
            with mock.patch.dict(fast_ui.os.environ, {
                    "ANYTAP_BAGUETTE_DIR": raw,
                    "ANYTAP_BIN_DIR": str(wrapper.parent),
            }):
                self.assertEqual(fast_ui.baguette_executable(), str(wrapper.resolve()))

    def test_explicit_baguette_overrides_managed_install(self) -> None:
        with mock.patch.dict(fast_ui.os.environ, {"ANYTAP_BAGUETTE": "~/custom/baguette"}):
            self.assertEqual(fast_ui.baguette_executable(), str(Path("~/custom/baguette").expanduser()))

    def test_missing_managed_baguette_uses_path_without_host_files(self) -> None:
        with tempfile.TemporaryDirectory() as raw, mock.patch.dict(fast_ui.os.environ, {
                "ANYTAP_BAGUETTE_DIR": str(Path(raw) / "empty-managed"),
                "ANYTAP_BIN_DIR": str(Path(raw) / "empty-bin"),
        }), mock.patch.object(fast_ui.shutil, "which", return_value=None) as which:
            fast_ui.os.environ.pop("ANYTAP_BAGUETTE", None)
            self.assertEqual(fast_ui.baguette_executable(), "baguette")
        which.assert_called_once_with("baguette")

    def test_automation_session_timeout_is_retried_once(self) -> None:
        timed_out = mock.Mock(returncode=1, stdout="", stderr="Error: Timed out creating the simulator remote automation session")
        good = mock.Mock(returncode=0, stdout="[]", stderr="")
        with mock.patch.object(fast_ui, "command", side_effect=[timed_out, good]) as run, \
                mock.patch.object(fast_ui.time, "sleep"):
            self.assertIs(fast_ui.axe("SIM", "tap", "-x", "1", "-y", "1"), good)
        self.assertEqual(run.call_count, 2)
        with mock.patch.object(fast_ui, "command", side_effect=[timed_out, timed_out]), \
                mock.patch.object(fast_ui.time, "sleep"):
            with self.assertRaisesRegex(fast_ui.FastUIError, "automation session"):
                fast_ui.axe("SIM", "tap", "-x", "1", "-y", "1")

    def test_simulatorkit_failure_suggests_developer_dir(self) -> None:
        failed = mock.Mock(returncode=1, stdout="", stderr="dyld: Library not loaded: /Library/Developer/PrivateFrameworks/SimulatorKit.framework")
        with mock.patch.object(fast_ui, "command", return_value=failed):
            with self.assertRaises(fast_ui.FastUIError) as caught:
                fast_ui.axe("SIM", "describe-ui")
        self.assertIn("AXe 1.8.0", str(caught.exception))

    def test_other_failure_has_no_hint(self) -> None:
        failed = mock.Mock(returncode=1, stdout="", stderr="element not found")
        with mock.patch.object(fast_ui, "command", return_value=failed):
            with self.assertRaises(fast_ui.FastUIError) as caught:
                fast_ui.axe("SIM", "tap")
        self.assertNotIn("DEVELOPER_DIR", str(caught.exception))
        self.assertIn("element not found", str(caught.exception))
        with mock.patch.object(fast_ui, "command", return_value=failed):
            self.assertIs(fast_ui.axe("SIM", "tap", check=False), failed)


class ReportVariantTests(unittest.TestCase):
    def test_variants_are_separate_rows_under_their_base_flow(self) -> None:
        import fast_ui_report
        base = {"simulator": "SIM1XXXX", "status": "pass", "total_seconds": 5.0, "_stamp": "1", "_dir": "d"}
        runs = [{**base, "task": task} for task in ("home@dark@xxl", "home-b", "home", "home@dark")]
        cells = fast_ui_report.latest_per_cell(runs)
        text = fast_ui_report.render(cells, {key: 1 for key in cells})
        rows = [line.split(" | ")[0].lstrip("| ") for line in text.splitlines()[2:6]]
        self.assertEqual(rows, ["home", "home@dark", "home@dark@xxl", "home-b"])
        self.assertIn("4/4 PASS", text)


@unittest.skipUnless(shutil.which("swiftc"), "needs swiftc (Xcode)")
class RunnerLogicTests(unittest.TestCase):
    def test_device_runner_prompt_rules_and_settling(self) -> None:
        here = Path(__file__).resolve().parent
        runner = here.parent / "device-runner" / "UITests"
        with tempfile.TemporaryDirectory() as raw:
            binary = Path(raw) / "checks"
            build = subprocess.run(
                ["swiftc", "-parse-as-library", str(runner / "PromptRules.swift"), str(runner / "Settle.swift"), str(runner / "Trail.swift"), str(runner / "Gestures.swift"), str(runner / "Requests.swift"),
                 str(here / "runner_logic_checks.swift"), "-o", str(binary)],
                capture_output=True, text=True,
            )
            self.assertEqual(build.returncode, 0, build.stderr)
            checks = subprocess.run([str(binary)], capture_output=True, text=True)
        self.assertEqual(checks.returncode, 0, checks.stdout + checks.stderr)


class ShutdownTests(unittest.TestCase):
    def run_shutdown(self, *argv: str) -> tuple[list[list[str]], str]:
        listed = {"devices": {"iOS-27": [
            {"udid": "A", "name": "iPhone 17", "state": "Booted"},
            {"udid": "B", "name": "iPhone 17e", "state": "Booted"},
        ]}}
        calls: list[list[str]] = []

        def fake(args: list[str], **_: object) -> subprocess.CompletedProcess[str]:
            calls.append(args)
            stdout = json.dumps(listed) if args[:3] == ["xcrun", "simctl", "list"] else ""
            if args[2:3] == ["spawn"] and args[3] == "A":
                stdout = ("75637\t0\tUIKitApplication:com.apple.Spotlight[2c9b][rb-legacy]\n"
                          "80001\t0\tUIKitApplication:com.example.carwidgets[1a2b][rb-legacy]\n")
            return subprocess.CompletedProcess(args, 0, stdout, "")

        out = io.StringIO()
        with mock.patch.object(fast_ui, "command", side_effect=fake), contextlib.redirect_stdout(out):
            self.assertEqual(fast_ui.run_shutdown(list(argv)), 0)
        return [call for call in calls if call[:3] == ["xcrun", "simctl", "shutdown"]], out.getvalue()

    def test_shuts_down_every_booted_simulator(self) -> None:
        shutdowns, out = self.run_shutdown()
        self.assertEqual(shutdowns, [["xcrun", "simctl", "shutdown", "A"], ["xcrun", "simctl", "shutdown", "B"]])
        self.assertIn("SHUTDOWN simulators=iPhone 17 (A), iPhone 17e (B)", out)

    def test_simulator_flag_spares_the_others(self) -> None:
        shutdowns, out = self.run_shutdown("--simulator", "B")
        self.assertEqual(shutdowns, [["xcrun", "simctl", "shutdown", "B"]])
        _, none = self.run_shutdown("--simulator", "Z")
        self.assertIn("SHUTDOWN none booted", none)

    def test_list_names_running_apps_and_shuts_nothing_down(self) -> None:
        shutdowns, out = self.run_shutdown("--list")
        self.assertEqual(shutdowns, [])
        self.assertIn("BOOTED iPhone 17 (A) apps=com.example.carwidgets", out)
        self.assertIn("BOOTED iPhone 17e (B) apps=none", out)
        self.assertIn("LIST booted=2", out)

    def test_shutdown_clears_persisted_duo_display(self) -> None:
        with tempfile.TemporaryDirectory() as raw, mock.patch.object(fast_ui, "LOCK_DIR", Path(raw)):
            fast_ui.persist_duo_display("A", "outer")
            fast_ui.ACTIVE_DUO_DISPLAY.clear()
            self.run_shutdown("--simulator", "A")
            fast_ui.ACTIVE_DUO_DISPLAY.clear()
            self.assertIsNone(fast_ui.active_duo_display("A"))


def pbxproj_with(script: str, name: str = "SwiftLint") -> str:
    escaped = script.replace("\\", "\\\\").replace('"', '\\"').replace("\n", "\\n")
    return (
        "\t\tAA /* Lint */ = {\n\t\t\tisa = PBXShellScriptBuildPhase;\n"
        f"\t\t\tname = {name};\n\t\t\tshellScript = \"{escaped}\";\n\t\t}};\n"
    )


class KeptInstallTests(unittest.TestCase):
    """A run without fresh_install must drive the build it just made, not the one installed."""

    @staticmethod
    def make_app(root: Path, name: str, code: bytes, resources: bytes = b"r") -> Path:
        app = root / name / "Demo.app"
        (app / "_CodeSignature").mkdir(parents=True)
        (app / "Info.plist").write_bytes(plistlib.dumps({"CFBundleExecutable": "Demo"}))
        (app / "Demo").write_bytes(b"stub")
        (app / "Demo.debug.dylib").write_bytes(code)
        (app / "_CodeSignature" / "CodeResources").write_bytes(resources)
        return app

    def run_install(self, built: Path, container: str, returncode: int = 0) -> list[list[str]]:
        calls: list[list[str]] = []
        self.result = None

        def fake(args, **_):
            calls.append(args)
            out = container if args[2] == "get_app_container" else ""
            return subprocess.CompletedProcess(args, returncode if args[2] == "get_app_container" else 0, out, "")
        with mock.patch.object(fast_ui, "command", side_effect=fake):
            self.result = fast_ui.install_if_changed("SIM", "com.example.demo", built)
        return [call for call in calls if call[2] == "install"]

    def test_same_build_is_not_reinstalled(self) -> None:
        with tempfile.TemporaryDirectory() as raw:
            built = self.make_app(Path(raw), "built", b"v1")
            installed = self.make_app(Path(raw), "installed", b"v1")
            self.assertEqual(self.run_install(built, f"{installed}\n"), [])
            self.assertIsNone(self.result)

    def test_changed_code_or_resources_reinstall_over_the_kept_app(self) -> None:
        with tempfile.TemporaryDirectory() as raw:
            built = self.make_app(Path(raw), "built", b"v2")
            old_code = self.make_app(Path(raw), "old-code", b"v1")
            old_assets = self.make_app(Path(raw), "old-assets", b"v2", b"old cards")
            for installed in (old_code, old_assets):
                self.assertEqual(self.run_install(built, str(installed)),
                                 [["xcrun", "simctl", "install", "SIM", str(built)]])
                self.assertEqual(self.result, "updated")

    def test_unsigned_bundle_hashes_every_file(self) -> None:
        with tempfile.TemporaryDirectory() as raw:
            built = self.make_app(Path(raw), "built", b"v1")
            installed = self.make_app(Path(raw), "installed", b"v1")
            for app in (built, installed):
                shutil.rmtree(app / "_CodeSignature")
                (app / "cards.json").write_text("[1, 2, 3, 4]")
            self.assertEqual(self.run_install(built, str(installed)), [])
            (built / "cards.json").write_text("[5, 6, 7, 8]")
            self.assertEqual(len(self.run_install(built, str(installed))), 1)

    def test_missing_or_unreadable_install_is_installed(self) -> None:
        with tempfile.TemporaryDirectory() as raw:
            built = self.make_app(Path(raw), "built", b"v1")
            self.assertEqual(len(self.run_install(built, "", returncode=2)), 1)
            self.assertEqual(self.result, "new")
            self.assertEqual(len(self.run_install(built, str(Path(raw) / "gone.app"))), 1)

    def run_kept(self, prebuilt: bool) -> tuple[mock.Mock, str, Path]:
        with tempfile.TemporaryDirectory() as raw:
            flow = Path(raw) / "kept.json"
            app = {"bundle_id": "com.example.app", "simulator": "SIM", "project_root": raw}
            if prebuilt:
                app.update({"prebuilt": True, "app_path": str(Path(raw) / "Demo.app")})
            flow.write_text(json.dumps({"version": 1, "name": "kept", "actions": [],
                                        "setup": {"fresh_install": False}, "app": app}))
            built = Path(raw) / "Demo.app"
            with mock.patch.object(fast_ui.sys, "argv", ["anytap simulator", str(flow)]), \
                    mock.patch.object(fast_ui, "resolve_simulator", return_value="SIM"), \
                    mock.patch.object(fast_ui, "prepare_app", return_value=(built, not prebuilt)), \
                    mock.patch.object(fast_ui, "install_if_changed", return_value="updated") as install, \
                    mock.patch.object(fast_ui, "command"), mock.patch.object(fast_ui, "apply_ui_settings"), \
                    mock.patch.object(fast_ui, "set_preferences"), mock.patch.object(fast_ui, "reset_preferences"), \
                    mock.patch.object(fast_ui, "restore_ui_settings"), mock.patch.object(fast_ui, "record"), \
                    mock.patch.object(fast_ui, "axe", side_effect=FakeAxe("[]")), \
                    contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(io.StringIO()) as err:
                fast_ui.main()
        return install, err.getvalue(), built

    def test_kept_install_run_installs_the_new_build(self) -> None:
        install, err, built = self.run_kept(prebuilt=False)
        install.assert_called_once_with("SIM", "com.example.app", built)
        self.assertIn("NOTE installed the current build of com.example.app over the older one", err)

    def test_prebuilt_app_is_driven_as_installed(self) -> None:
        install, err, _ = self.run_kept(prebuilt=True)
        install.assert_not_called()
        self.assertNotIn("NOTE installed", err)


class AppLogTests(unittest.TestCase):
    """`--app-log` on Simulator: every launch of the app appends its console to one spool,
    which ends up as <artifacts>/app.log, with or without a PASS."""

    def run_flow(self, actions: list[dict], app_log: bool = True, stale: str = "",
                 setup: dict | None = None, extra: list[str] | None = None) -> tuple[int, list, str, Path, Path]:
        raw = tempfile.mkdtemp()
        self.addCleanup(shutil.rmtree, raw, True)
        raw = str(Path(raw).resolve())
        spool_dir = Path(raw) / "spool"
        flow = Path(raw) / "amp.json"
        flow.write_text(json.dumps({"version": 1, "name": "amp", "actions": actions,
                                    "setup": {"fresh_install": False, **(setup or {})},
                                    "app": {"bundle_id": "com.example.app", "simulator": "SIM",
                                            "project_root": raw, "prebuilt": True}}))
        if stale:
            spool_dir.mkdir()
            (spool_dir / "SIM.log").write_text(stale)
        launches: list = []

        def fake(args, **kwargs):
            if args[:3] == ["xcrun", "simctl", "launch"]:
                launches.append((list(args), kwargs.get("env")))
                for arg in args:
                    if arg.startswith("--stdout="):
                        with open(arg.split("=", 1)[1], "a") as log:
                            log.write(f"[TRACKING][Amplitude] event=launch{len(launches)} params=[:]\n")
            return subprocess.CompletedProcess(args, 0, "", "")

        argv = ["anytap simulator", str(flow), "--artifacts", str(Path(raw) / "run")]
        with mock.patch.object(fast_ui.sys, "argv", argv + (["--app-log"] if app_log else []) + (extra or [])), \
                mock.patch.object(fast_ui, "APP_LOG_DIR", spool_dir), \
                mock.patch.object(fast_ui, "resolve_simulator", return_value="SIM"), \
                mock.patch.object(fast_ui, "prepare_app", return_value=(None, False)), \
                mock.patch.object(fast_ui, "command", side_effect=fake), \
                mock.patch.object(fast_ui, "apply_ui_settings"), mock.patch.object(fast_ui, "set_preferences"), \
                mock.patch.object(fast_ui, "reset_preferences"), mock.patch.object(fast_ui, "restore_ui_settings"), \
                mock.patch.object(fast_ui, "record"), mock.patch.object(fast_ui, "screenshot"), \
                mock.patch.object(fast_ui, "axe", side_effect=FakeAxe("[]")), \
                contextlib.redirect_stdout(io.StringIO()) as out, contextlib.redirect_stderr(io.StringIO()) as err:
            code = fast_ui.main()
        self.assertIsNone(fast_ui.APP_LOG)
        return code, launches, out.getvalue() + err.getvalue(), Path(raw) / "run", spool_dir

    def test_every_launch_of_the_app_appends_to_app_log(self) -> None:
        code, launches, output, run, spool = self.run_flow([
            {"type": "launch", "app": "com.apple.Preferences"}, {"type": "launch"},
        ])
        self.assertEqual(code, 0, output)
        mine = [(args, env) for args, env in launches if "com.example.app" in args]
        self.assertEqual(len(mine), 2)
        for args, env in mine:
            self.assertIn(f"--stdout={spool / 'SIM.log'}", args)
            self.assertIn(f"--stderr={spool / 'SIM.log'}", args)
            self.assertEqual(env["SIMCTL_CHILD_NSUnbufferedIO"], "YES")
            self.assertEqual(env["PATH"], os.environ["PATH"])
        self.assertIn("--terminate-running-process", mine[0][0])
        other = next(args for args, _ in launches if "com.apple.Preferences" in args)
        self.assertFalse(any(arg.startswith("--stdout") for arg in other))
        log = (run / "app.log").read_text()
        self.assertEqual(log.count("[TRACKING][Amplitude]"), 2)
        self.assertFalse((spool / "SIM.log").exists())
        self.assertIn(f"app_log=", output)
        self.assertEqual(json.loads((run / "metrics.json").read_text())["app_log"], str(run / "app.log"))

    def test_app_log_is_a_snapshot_the_still_running_app_cannot_extend(self) -> None:
        with tempfile.TemporaryDirectory() as raw:
            artifacts = Path(raw) / "run"
            artifacts.mkdir()
            with mock.patch.object(fast_ui, "APP_LOG_DIR", Path(raw) / "spool"):
                spool = fast_ui.start_app_log("SIM", "com.example.app")
                with spool.open("a") as app:  # the app's own handle, as simctl gives it
                    app.write("during\n")
                    app.flush()
                    log = fast_ui.collect_app_log(artifacts)
                    app.write("after the run\n")
            self.assertEqual(log.read_text(), "during\n")
            self.assertFalse(spool.exists())
            self.assertIsNone(fast_ui.APP_LOG)

    def test_a_failed_run_keeps_its_app_log(self) -> None:
        code, _, output, run, spool = self.run_flow([{"type": "wait", "label": "Nope", "timeout": 0.2}])
        self.assertEqual(code, 1)
        self.assertIn("FAIL task=amp", output)
        self.assertIn("app_log=", output)
        self.assertIn("event=launch1", (run / "app.log").read_text())
        self.assertFalse((spool / "SIM.log").exists())

    def test_a_killed_runs_spool_is_not_carried_over(self) -> None:
        _, _, _, run, _ = self.run_flow([], stale="[TRACKING][Amplitude] event=old params=[:]\n")
        self.assertNotIn("event=old", (run / "app.log").read_text())

    def test_relaunch_false_still_restarts_the_app_to_keep_its_console(self) -> None:
        code, launches, output, _, _ = self.run_flow([], setup={"relaunch": False})
        self.assertEqual(code, 0, output)
        self.assertIn("--terminate-running-process", launches[0][0])
        self.assertIn("NOTE --app-log restarts com.example.app (relaunch: false is ignored)", output)
        code, launches, output, _, _ = self.run_flow([], app_log=False, setup={"relaunch": False})
        self.assertNotIn("--terminate-running-process", launches[0][0])
        self.assertNotIn("NOTE --app-log", output)

    def test_activate_is_captured_too(self) -> None:
        code, launches, output, run, _ = self.run_flow([{"type": "terminate"}, {"type": "activate"}])
        self.assertEqual(code, 0, output)
        self.assertEqual(len(launches), 2)
        self.assertTrue(any(arg.startswith("--stdout=") for arg in launches[1][0]))
        self.assertEqual((run / "app.log").read_text().count("[TRACKING]"), 2)

    def test_an_interrupted_run_keeps_its_app_log(self) -> None:
        def stop(*_args, **_kwargs):
            raise fast_ui.Interrupted("interrupted by SIGTERM")
        with mock.patch.object(fast_ui, "wait_selector", side_effect=stop):
            code, _, output, run, spool = self.run_flow([{"type": "wait", "label": "Go"}])
        self.assertEqual(code, 130)
        self.assertIn("event=launch1", (run / "app.log").read_text())
        self.assertEqual(json.loads((run / "metrics.json").read_text())["app_log"], str(run / "app.log"))
        self.assertFalse((spool / "SIM.log").exists())

    def test_build_only_starts_no_spool(self) -> None:
        code, launches, output, run, spool = self.run_flow([], extra=["--build-only"])
        self.assertEqual(code, 0, output)
        self.assertEqual(launches, [])
        self.assertFalse(spool.exists())
        self.assertFalse((run / "app.log").exists())

    def test_a_spool_that_cannot_be_deleted_does_not_fail_the_run(self) -> None:
        real_unlink = Path.unlink

        def unlink(path, *args, **kwargs):
            if path.name == "SIM.log" and path.parent.name == "spool":
                raise PermissionError("read-only")
            return real_unlink(path, *args, **kwargs)
        with mock.patch.object(Path, "unlink", unlink):
            code, _, output, run, _ = self.run_flow([])
        self.assertEqual(code, 0, output)
        self.assertIn("PASS task=amp", output)
        self.assertIn("event=launch1", (run / "app.log").read_text())

    def test_without_the_flag_nothing_is_captured(self) -> None:
        code, launches, output, run, spool = self.run_flow([], app_log=False)
        self.assertEqual(code, 0, output)
        self.assertFalse(any(arg.startswith("--stdout") for args, _ in launches for arg in args))
        self.assertIsNone(launches[0][1])
        self.assertFalse((run / "app.log").exists())
        self.assertFalse(spool.exists())
        self.assertNotIn("app_log=", output)


class RunnerAgeTests(unittest.TestCase):
    def test_status_age_names_start_and_hours(self) -> None:
        import fast_device
        with tempfile.TemporaryDirectory() as raw:
            state = Path(raw) / "server.json"
            with mock.patch.object(fast_device, "server_state_path", return_value=state):
                self.assertEqual(fast_device.runner_age("U"), "")
                state.write_text(json.dumps({"pid": 1}))
                self.assertEqual(fast_device.runner_age("U"), "")
                state.write_text(json.dumps({"pid": 1, "started": 1000.0}))
                age = fast_device.runner_age("U", now=1000.0 + 3 * 3600 + 7 * 60)
                self.assertIn(" up=3h07m", age)
                self.assertIn("since=", age)
                self.assertIn("up=5m", fast_device.runner_age("U", now=1000.0 + 300))


class PreferenceDeleteTests(unittest.TestCase):
    """Seeded keys must reach the app on a kept install, whose own plist wins over the
    simulator's user domain, and must leave both again in teardown."""

    def calls_with(self, own_plist: bool, fn, export: bytes | None = None) -> list[list[str]]:
        export = plistlib.dumps({"seenPopupVersion": 3}) if export is None else export
        with tempfile.TemporaryDirectory() as raw:
            prefs = Path(raw) / "Library" / "Preferences"
            prefs.mkdir(parents=True)
            if own_plist:
                (prefs / "com.example.app.plist").write_bytes(plistlib.dumps({"seenPopupVersion": 3}))
            self.plist = str(prefs / "com.example.app.plist")

            def fake(args, **_):
                out = f"{raw}\n" if args[2] == "get_app_container" else ""
                if args[5:6] == ["export"]:
                    out = export.decode()
                return subprocess.CompletedProcess(args, 0 if out or args[5:6] != ["export"] else 1, out, "")
            with mock.patch.object(fast_ui, "command", side_effect=fake) as command:
                self.returned = fn()
        return [call.args[0] for call in command.call_args_list
                if call.args[0][2] != "get_app_container" and call.args[0][5:6] != ["export"]]

    def test_kept_install_seeds_and_removes_in_the_apps_own_plist(self) -> None:
        recorded: list[dict] = []
        calls = self.calls_with(True, lambda: fast_ui.set_preferences(
            "SIM", "com.example.app", {"seenPopupVersion": None, "isPremium": True}, record=recorded.append))
        self.assertEqual(recorded, [{"seenPopupVersion": "<integer>3</integer>", "isPremium": None}])
        self.assertEqual(calls[0], ["xcrun", "simctl", "terminate", "SIM", "com.example.app"])
        spawn = ["xcrun", "simctl", "spawn", "SIM", "defaults"]
        self.assertEqual(calls[1:], [
            spawn + ["delete", "com.example.app", "seenPopupVersion"],
            spawn + ["delete", self.plist, "seenPopupVersion"],
            spawn + ["write", "com.example.app", "isPremium", "-bool", "true"],
            spawn + ["write", self.plist, "isPremium", "-bool", "true"],
        ])
        # What the app held before, for teardown to put back.
        self.assertEqual(self.returned, {"seenPopupVersion": "<integer>3</integer>", "isPremium": None})

    def test_unreadable_app_plist_is_never_overwritten(self) -> None:
        for export in (b"", b"<?xml version='1.0'?><plist><dict><key>a\x01</key></dict></plist>"):
            recorded: list[dict] = []
            calls = self.calls_with(True, lambda: fast_ui.set_preferences(
                "SIM", "com.example.app", {"isPremium": True}, record=recorded.append), export=export)
            self.assertFalse([call for call in calls if self.plist in call])
            self.assertEqual((self.returned, recorded), ({}, []))

    def test_without_a_recorder_the_apps_plist_is_left_alone(self) -> None:
        # A session never tears preferences down, so it must not change what it cannot restore.
        calls = self.calls_with(True, lambda: fast_ui.set_preferences(
            "SIM", "com.example.app", {"isPremium": True}))
        self.assertEqual(calls, [["xcrun", "simctl", "spawn", "SIM", "defaults", "write", "com.example.app",
                                  "isPremium", "-bool", "true"]])

    def test_the_old_values_are_recorded_before_the_first_write(self) -> None:
        order: list[str] = []
        real = fast_ui.write_preference
        with mock.patch.object(fast_ui, "write_preference",
                               side_effect=lambda *a: (order.append("write"), real(*a))):
            self.calls_with(True, lambda: fast_ui.set_preferences(
                "SIM", "com.example.app", {"isPremium": True}, record=lambda _: order.append("record")))
        self.assertEqual(order[0], "record")

    def test_unrecorded_keys_are_not_touched_in_the_apps_plist(self) -> None:
        calls = self.calls_with(True, lambda: fast_ui.delete_preferences(
            "SIM", "com.example.app", ["isPremium", "theme"], {"theme": None}))
        self.assertNotIn(["xcrun", "simctl", "spawn", "SIM", "defaults", "delete", self.plist, "isPremium"], calls)
        self.assertIn(["xcrun", "simctl", "spawn", "SIM", "defaults", "delete", self.plist, "theme"], calls)
        nothing = self.calls_with(True, lambda: fast_ui.delete_preferences("SIM", "com.example.app", ["isPremium"]))
        self.assertEqual(nothing, [["xcrun", "simctl", "spawn", "SIM", "defaults", "delete", "com.example.app", "isPremium"]])

    def test_teardown_puts_the_apps_own_value_back(self) -> None:
        before = {"seenPopupVersion": "<integer>3</integer>", "isPremium": None}
        with mock.patch.object(fast_ui.subprocess, "Popen"):
            calls = self.calls_with(True, lambda: fast_ui.teardown(
                "SIM", "com.example.app", {"app_preferences_before": before}, {},
                {"seenPopupVersion": None, "isPremium": True}, False, False))
        spawn = ["xcrun", "simctl", "spawn", "SIM", "defaults"]
        self.assertIn(spawn + ["write", self.plist, "seenPopupVersion", "<integer>3</integer>"], calls)
        self.assertIn(spawn + ["delete", self.plist, "isPremium"], calls)
        self.assertNotIn(spawn + ["delete", self.plist, "seenPopupVersion"], calls)

    def test_plist_fragment_round_trips_every_type(self) -> None:
        for value in (True, 3, 1.5, "x<y", b"\x00\x01", [1, "a"], {"k": False}):
            fragment = fast_ui.plist_fragment(value)
            wrapped = f'<?xml version="1.0"?><plist version="1.0">{fragment}</plist>'
            self.assertEqual(plistlib.loads(wrapped.encode()), value)

    def test_relaunch_false_keeps_the_running_app(self) -> None:
        calls = self.calls_with(True, lambda: fast_ui.set_preferences(
            "SIM", "com.example.app", {"isPremium": True}, stop_app=False, record=lambda _: None))
        self.assertNotIn("terminate", [call[2] for call in calls])

    def test_fresh_install_only_writes_the_user_domain(self) -> None:
        calls = self.calls_with(False, lambda: fast_ui.set_preferences(
            "SIM", "com.example.app", {"seenPopupVersion": None, "isPremium": True}, record=lambda _: None))
        self.assertEqual([call[2] for call in calls], ["spawn", "spawn"])
        self.assertTrue(all(call[6] == "com.example.app" for call in calls))

    def test_reset_removes_seeded_keys_from_the_user_domain_only(self) -> None:
        calls = self.calls_with(True, lambda: fast_ui.reset_preferences(
            "SIM", "com.example.app", {"isPremium": True}, fresh_install=False))
        self.assertIn(["xcrun", "simctl", "spawn", "SIM", "defaults", "delete", "com.example.app", "isPremium"], calls)
        self.assertFalse([call for call in calls if self.plist in call])

    def test_null_preference_is_refused_on_a_device_with_the_workaround(self) -> None:
        import fast_device
        with self.assertRaisesRegex(fast_device.FastDeviceError, "only on Simulator.*unset"):
            fast_device.preference_arguments({"seenPopupVersion": None})


class LintTests(unittest.TestCase):
    def report(self, script: str) -> tuple[str, list[str]]:
        with tempfile.TemporaryDirectory() as raw:
            project = Path(raw) / "App.xcodeproj"
            project.mkdir()
            (project / "project.pbxproj").write_text(pbxproj_with(script))
            return fast_ui.lint_report(project)

    def test_plain_swiftlint_is_shimmed(self) -> None:
        self.assertEqual(self.report("if which swiftlint >/dev/null; then\n  swiftlint\nfi\n"), ("shimmed", ["SwiftLint"]))

    def test_path_prepend_is_shimmed_in_sh_and_reported_in_zsh(self) -> None:
        script = 'if [[ "$(uname -m)" == arm64 ]]; then\n  export PATH="/opt/homebrew/bin:$PATH"\nfi\nswiftlint\n'
        self.assertEqual(self.report(script), ("shimmed", ["SwiftLint"]))
        with tempfile.TemporaryDirectory() as raw:
            project = Path(raw) / "App.xcodeproj"
            project.mkdir()
            (project / "project.pbxproj").write_text(
                pbxproj_with(script).replace("isa = PBXShellScriptBuildPhase;", "isa = PBXShellScriptBuildPhase;\n\t\t\tshellPath = /bin/zsh;"))
            state, detail = fast_ui.lint_report(project)
        self.assertEqual(state, "not-shimmable")
        self.assertIn("prepends to PATH", detail[0])

    def test_the_function_beats_a_path_prepend(self) -> None:
        """What a sh run-script phase in SwiftLint's README form runs under a skipped build."""
        with tempfile.TemporaryDirectory() as raw:
            real = Path(raw) / "swiftlint"
            real.write_text("#!/bin/sh\necho REAL; exit 2\n")
            real.chmod(0o755)
            env = fast_ui.lint_skip_env({"PATH": "/usr/bin:/bin"})
            result = fast_ui.subprocess.run(
                ["/bin/sh", "-c", f'export PATH="{raw}:$PATH"\nif which swiftlint >/dev/null; then swiftlint; fi'],
                capture_output=True, text=True, env=env,
            )
        self.assertEqual(result.returncode, 0)
        self.assertIn("swiftlint skipped", result.stdout)

    def test_absolute_path_is_reported(self) -> None:
        state, detail = self.report('"${PODS_ROOT}/SwiftLint/swiftlint"\n')
        self.assertEqual(state, "not-shimmable")
        self.assertIn("by path", detail[0])

    def test_no_lint_phase(self) -> None:
        self.assertEqual(self.report("echo hi\n"), ("none", []))

    def test_build_failure_names_lint_and_first_error(self) -> None:
        output = "A.swift:3:1: error: Line Length Violation: too long (line_length)\n** BUILD FAILED **\n"
        message = fast_ui.build_failure(output, "on", ["SwiftLint"])
        self.assertIn("SwiftLint", message)
        self.assertIn("first error: A.swift:3:1: error: Line Length Violation", message)
        self.assertNotIn("incremental", message)

    def test_skip_lint_default_and_overrides(self) -> None:
        with mock.patch.dict(fast_ui.os.environ, {}, clear=True):
            self.assertTrue(fast_ui.skip_lint_enabled({}))
            self.assertFalse(fast_ui.skip_lint_enabled({"skip_lint": False}))
        with mock.patch.dict(fast_ui.os.environ, {"FAST_UI_SKIP_LINT": "0"}):
            self.assertFalse(fast_ui.skip_lint_enabled({"skip_lint": True}))

    def test_shim_is_executable_noop(self) -> None:
        shim = fast_ui.SHIM_DIR / "swiftlint"
        result = fast_ui.subprocess.run([str(shim), "lint", "--strict"], capture_output=True, text=True)
        self.assertEqual(result.returncode, 0)


class LeaseTests(unittest.TestCase):
    def test_second_run_on_same_simulator_is_busy(self) -> None:
        with tempfile.TemporaryDirectory() as raw, mock.patch.object(fast_ui, "LOCK_DIR", Path(raw)):
            first = fast_ui.SimulatorLease("SIM", Path("a.json"))
            first.acquire(0)
            with self.assertRaisesRegex(fast_ui.FastUIError, "simulator busy"):
                fast_ui.SimulatorLease("SIM", Path("b.json")).acquire(0)
            with self.assertRaisesRegex(fast_ui.FastUIError, "simulator busy"):
                fast_ui.ensure_not_busy("SIM")
            first.release(clean=True)
            fast_ui.ensure_not_busy("SIM")

    def test_killed_run_is_repaired_by_the_next(self) -> None:
        with tempfile.TemporaryDirectory() as raw, mock.patch.object(fast_ui, "LOCK_DIR", Path(raw)), \
                mock.patch.object(fast_ui, "command") as command, mock.patch.object(fast_ui, "restore_ui_settings"), \
                mock.patch.object(fast_ui, "stop_stale_recorder"), mock.patch("sys.stderr"):
            killed = fast_ui.SimulatorLease("SIM", Path("a.json"))
            killed.acquire(0)
            killed.touch("status_bar")
            killed.touch("bundle_id", "com.example.app")
            killed.release(clean=False)
            following = fast_ui.SimulatorLease("SIM", Path("b.json"))
            following.acquire(0)
            following.release(clean=True)
        issued = [call.args[0] for call in command.call_args_list]
        self.assertIn(["xcrun", "simctl", "status_bar", "SIM", "clear"], issued)
        self.assertIn(["xcrun", "simctl", "terminate", "SIM", "com.example.app"], issued)
        self.assertEqual(following.repaired, ["status_bar", "bundle_id"])

    def test_killed_run_puts_the_apps_own_preference_back(self) -> None:
        with tempfile.TemporaryDirectory() as raw, mock.patch.object(fast_ui, "LOCK_DIR", Path(raw)), \
                mock.patch.object(fast_ui, "command"), mock.patch.object(fast_ui, "restore_ui_settings"), \
                mock.patch.object(fast_ui, "delete_preferences") as delete, \
                mock.patch.object(fast_ui, "stop_stale_recorder"), mock.patch("sys.stderr"):
            killed = fast_ui.SimulatorLease("SIM", Path("a.json"))
            killed.acquire(0)
            killed.touch("bundle_id", "com.example.app")
            killed.touch("preferences", ["onboardingDone"])
            killed.touch("app_preferences_before", {"onboardingDone": "<true/>"})
            killed.release(clean=False)
            following = fast_ui.SimulatorLease("SIM", Path("b.json"))
            following.acquire(0)
            following.release(clean=True)
        delete.assert_called_once_with("SIM", "com.example.app", ["onboardingDone"], {"onboardingDone": "<true/>"})


class SessionTests(unittest.TestCase):
    def test_save_adds_settle_to_scrolls_and_keeps_flow(self) -> None:
        with tempfile.TemporaryDirectory() as raw:
            tmp = Path(raw)
            flow = tmp / "flow.json"
            flow.write_text(json.dumps({"version": 1, "name": "x", "app": {"simulator": "SIM"}, "actions": []}))
            session = tmp / "session.json"
            session.write_text(json.dumps({
                "flow": str(flow), "udid": "SIM", "bundle_id": "b", "setup": {}, "artifacts": str(tmp),
                "actions": [{"type": "scroll_to", "label": "Row"}, {"type": "tap_label", "label": "Row"},
                            {"type": "swipe", "direction": "up", "settle": False}],
            }))
            with mock.patch.object(fast_ui, "session_pointer", return_value=tmp / "pointer"), mock.patch("sys.stdout"):
                (tmp / "pointer").write_text(str(session))
                self.assertEqual(fast_ui.session_main(["save", "--no-verify"]), 0)
            saved = json.loads(flow.read_text())
        self.assertEqual(saved["name"], "x")
        self.assertEqual(saved["actions"], [
            {"type": "scroll_to", "label": "Row", "settle": True}, {"type": "tap_label", "label": "Row"},
            {"type": "swipe", "direction": "up", "settle": False},
        ])



class DeviceLauncherTests(unittest.TestCase):
    def setUp(self) -> None:
        # Per-iPhone state (labels, conditions, app logs) never lands in the real cache.
        import fast_device
        cache = tempfile.TemporaryDirectory()
        self.addCleanup(cache.cleanup)
        patcher = mock.patch.object(fast_device, "CACHE_ROOT", Path(cache.name))
        patcher.start()
        self.addCleanup(patcher.stop)
        self.cache = Path(cache.name)

    GOOD_DETAILS = {
        "connectionProperties": {"pairingState": "paired", "tunnelState": "connected", "transportType": "wired"},
        "deviceProperties": {"name": "tester’s iPhone", "osVersionNumber": "26.7.1",
                             "developerModeStatus": "enabled", "ddiServicesAvailable": True},
    }

    def test_device_screenshot_names_keep_a_single_png_extension(self) -> None:
        import base64
        import fast_device
        png = base64.b64encode(b"\x89PNG fake").decode()
        response = {"screenshots": [{"name": "general.png", "png": png}, {"name": "step-02", "png": png},
                                    {"name": "Upper.PNG", "png": png}]}
        with tempfile.TemporaryDirectory() as raw:
            saved = fast_device.save_screenshots(response, Path(raw))
            self.assertEqual(sorted(Path(path).name for path in saved),
                             ["Upper.PNG", "general.png", "step-02.png"])
            self.assertEqual(sorted(item.name for item in Path(raw).iterdir()),
                             ["Upper.PNG", "general.png", "step-02.png"])

    def test_device_list_details_make_preflight_one_devicectl_call(self) -> None:
        import fast_device
        payload = {"result": {"devices": [{
            "hardwareProperties": {"udid": "U", "reality": "physical", "platform": "iOS"},
            **self.GOOD_DETAILS,
        }]}}
        calls: list[list[str]] = []

        def fake_run(arguments, **_kwargs):
            calls.append(arguments)
            Path(arguments[arguments.index("--json-output") + 1]).write_text(json.dumps(payload))
            return mock.Mock(returncode=0, stdout="", stderr="")

        with tempfile.TemporaryDirectory() as raw, mock.patch.object(fast_device, "CACHE_ROOT", Path(raw)), \
                mock.patch.object(fast_device, "run", side_effect=fake_run), \
                mock.patch.object(fast_device, "developer_dir_for", return_value="/Xcode"), \
                mock.patch.object(fast_device, "signing_profile_lists_device", return_value=True):
            device = fast_device.resolve_device("U")
            fast_device.preflight_device(device)
        self.assertEqual(len(calls), 1)
        self.assertEqual(calls[0][:4], ["xcrun", "devicectl", "list", "devices"])

    def test_preflight_details_are_briefly_cached_per_udid(self) -> None:
        import fast_device
        device = {"udid": "U", "name": "tester", "os": "26.7.1", "connected": True}
        with tempfile.TemporaryDirectory() as raw, mock.patch.object(fast_device, "CACHE_ROOT", Path(raw)), \
                mock.patch.object(fast_device, "device_details", return_value=self.GOOD_DETAILS) as details:
            self.assertEqual(fast_device.fast_device_details(device, now=100), self.GOOD_DETAILS)
            self.assertEqual(fast_device.fast_device_details(device, now=101), self.GOOD_DETAILS)
            self.assertEqual(fast_device.fast_device_details(device, now=104), self.GOOD_DETAILS)
        self.assertEqual(details.call_count, 2)

    def test_preflight_stops_at_each_readiness_gap_with_a_fix(self) -> None:
        import fast_device
        cases = (
            ("connectionProperties", "pairingState", "unpaired", "not paired/trusted"),
            ("connectionProperties", "tunnelState", "disconnected", "not connected"),
            ("deviceProperties", "developerModeStatus", "disabled", "Developer Mode is off"),
            ("deviceProperties", "ddiServicesAvailable", False, "developer disk image is not mounted"),
        )
        device = {"udid": "U", "name": "tester", "os": "26.7.1", "connected": True}
        for section, key, value, message in cases:
            details = json.loads(json.dumps(self.GOOD_DETAILS))
            details[section][key] = value
            with self.subTest(gap=key), mock.patch.object(fast_device, "fast_device_details", return_value=details), \
                    self.assertRaisesRegex(fast_device.PreflightError, message):
                fast_device.preflight_device(dict(device))
        with mock.patch.object(fast_device, "fast_device_details", return_value=self.GOOD_DETAILS), \
                mock.patch.object(fast_device, "developer_dir_for", side_effect=fast_device.FastDeviceError("SDKs: [26]")), \
                self.assertRaisesRegex(fast_device.PreflightError, "install a matching Xcode"):
            fast_device.preflight_device(dict(device))
        with mock.patch.object(fast_device, "fast_device_details", return_value=self.GOOD_DETAILS), \
                mock.patch.object(fast_device, "developer_dir_for", return_value="/Xcode"), \
                mock.patch.object(fast_device, "signing_profile_lists_device", return_value=False), \
                self.assertRaisesRegex(fast_device.PreflightError, "no development signing profile lists"):
            fast_device.preflight_device(dict(device))

    def test_runtime_log_failures_have_actionable_fixes(self) -> None:
        import fast_device
        cases = {
            "Rejecting automation session connection because Automation Mode is not enabled": "Enable UI Automation",
            "Application launch failed: Untrusted Developer": "VPN & Device Management",
            "The device is busy: Preparing device support; Copying shared cache files": "retry later",
            "The version of the OS on the device is newer than the version of Xcode": "set DEVELOPER_DIR",
            "Developer Mode cannot be enabled because a passcode is required": "set a device passcode",
            "Device disconnected while trying to start test session": "disconnected mid-run",
            "Xcode cannot launch tests because the device is locked": "unlock it and run again",
        }
        for log, fix in cases.items():
            with self.subTest(log=log):
                self.assertIn(fix, fast_device.runtime_failure(log) or "")

    def test_save_dumps_writes_nodes_and_keeps_the_report_short(self) -> None:
        import fast_device

        nodes = [{"label": "More Info", "type": "Button", "frame": {"x": 350, "y": 120, "width": 44, "height": 44}}]
        results = [{"step": 2, "name": "wifi", "labels": ["More Info"], "nodes": nodes}, {"step": 3}]
        with tempfile.TemporaryDirectory() as raw:
            saved = fast_device.save_dumps(results, Path(raw))
            self.assertEqual(saved, [str(Path(raw) / "wifi-ui.json")])
            self.assertEqual(json.loads((Path(raw) / "wifi-ui.json").read_text()), nodes)
        self.assertNotIn("nodes", results[0])
        self.assertEqual(results[0]["path"], saved[0])

    def test_a_usb_iphone_is_picked_before_one_on_wi_fi(self) -> None:
        import fast_device
        def listed(udid, transport, tunnel="connected"):
            return {"hardwareProperties": {"udid": udid, "reality": "physical", "platform": "iOS"},
                    "connectionProperties": {"pairingState": "paired", "tunnelState": tunnel, "transportType": transport},
                    "deviceProperties": {"name": f"Phone {udid}", "osVersionNumber": "26.6"}}

        def fake_run(devices):
            def run(arguments, **_kwargs):
                Path(arguments[arguments.index("--json-output") + 1]).write_text(json.dumps({"result": {"devices": devices}}))
                return mock.Mock(returncode=0, stdout="", stderr="")
            return run

        with mock.patch.object(fast_device, "run", side_effect=fake_run([listed("W", "localNetwork"), listed("U", "wired")])):
            self.assertEqual(fast_device.resolve_device(None)["udid"], "U")
            self.assertEqual(fast_device.resolve_device("Phone W")["udid"], "W")
        with mock.patch.object(fast_device, "run", side_effect=fake_run([listed("W", "localNetwork")])):
            self.assertEqual(fast_device.resolve_device(None)["udid"], "W")
        with mock.patch.object(fast_device, "run", side_effect=fake_run([listed("W", "localNetwork"), listed("X", "localNetwork")])), \
                self.assertRaisesRegex(fast_device.FastDeviceError, r"2 connected \(Wi-Fi\) iPhones"):
            fast_device.resolve_device(None)

    def test_preflight_on_wi_fi_warns_but_goes_on(self) -> None:
        import fast_device
        details = json.loads(json.dumps(self.GOOD_DETAILS))
        details["connectionProperties"]["transportType"] = "localNetwork"
        device = {"udid": "U", "name": "tester", "os": "26.7.1", "connected": True}
        with mock.patch.object(fast_device, "fast_device_details", return_value=details), \
                mock.patch.object(fast_device, "developer_dir_for", return_value="/Xcode"), \
                mock.patch.object(fast_device, "signing_profile_lists_device", return_value=True), \
                mock.patch("sys.stderr", new_callable=io.StringIO) as err:
            fast_device.preflight_device(device)
        self.assertIn("WARN tester: connected over Wi-Fi, not USB", err.getvalue())
        self.assertIsNone(fast_device.wifi_note(self.GOOD_DETAILS))

    def test_resolve_device_matches_partial_name_only_when_unique(self) -> None:
        import fast_device
        devices = [{"udid": "A", "name": "iPhone - Blue - 27", "os": "27.0", "connected": True},
                   {"udid": "B", "name": "iPhone 16 - 26.2", "os": "26.2", "connected": True},
                   {"udid": "C", "name": "iPhone 16 blue 18.6.2", "os": "18.6", "connected": False}]
        with mock.patch.object(fast_device, "physical_devices", return_value=devices):
            self.assertEqual(fast_device.resolve_device("blue - 27")["udid"], "A")
            with self.assertRaisesRegex(fast_device.FastDeviceError, "matches 2 iPhones"):
                fast_device.resolve_device("iPhone 16")

    def test_prepare_flow_keeps_wait_for_idle(self) -> None:
        import fast_device
        prepared = fast_device.prepare_flow({"version": 1, "setup": {"wait_for_idle": False, "preferences": {"a": True}}})
        self.assertFalse(prepared["setup"]["wait_for_idle"])

    def test_prepare_flow_only_adds_appearance_when_requested(self) -> None:
        import fast_device
        plain = fast_device.prepare_flow({"version": 1, "setup": {}})
        dark = fast_device.prepare_flow({"version": 1, "setup": {}}, appearance="dark")
        self.assertNotIn("appearance", plain["setup"])
        self.assertEqual(dark["setup"]["appearance"], "dark")

    def test_do_passes_no_idle_wait_into_the_request(self) -> None:
        import fast_device
        reply = {"status": "pass", "results": [], "labels": []}
        with mock.patch.object(fast_device, "resolve_device", return_value={"udid": "U", "name": "X"}), \
                mock.patch.object(fast_device, "preflight_device"), \
                mock.patch.object(fast_device, "start_server"), \
                mock.patch.object(fast_device, "request", return_value=dict(reply)) as request, \
                tempfile.TemporaryDirectory() as raw:
            fast_device.run_command(["do", '[{"type":"wait","label":"A"}]', "--no-idle-wait", "--out", raw])
            fast_device.run_command(["do", '{"type":"wait","label":"A"}', "--out", raw])
        self.assertIs(request.call_args_list[0].args[1]["wait_for_idle"], False)
        # Off by default too: the runner settles on its own; `--idle-wait` turns XCTest's wait back on.
        self.assertIs(request.call_args_list[1].args[1]["wait_for_idle"], False)
        with mock.patch.object(fast_device, "resolve_device", return_value={"udid": "U", "name": "X"}), \
                mock.patch.object(fast_device, "preflight_device"), \
                mock.patch.object(fast_device, "start_server"), \
                mock.patch.object(fast_device, "request", return_value=dict(reply)) as request, \
                tempfile.TemporaryDirectory() as raw:
            fast_device.run_command(["do", '{"type":"wait","label":"A"}', "--idle-wait", "--out", raw])
        self.assertNotIn("wait_for_idle", request.call_args.args[1])

    def test_lock_is_the_runners_last_request(self) -> None:
        import fast_device
        out = io.StringIO()
        with mock.patch.object(fast_device, "resolve_device", return_value={"udid": "U", "name": "X"}), \
                mock.patch.object(fast_device, "preflight_device"), \
                mock.patch.object(fast_device, "start_server") as start, \
                mock.patch.object(fast_device, "request", return_value={"status": "pass"}) as request, \
                mock.patch.object(fast_device, "release_runner") as release, contextlib.redirect_stdout(out):
            self.assertEqual(fast_device.run_command(["lock", "--device", "X"]), 0)
        start.assert_called_once()
        self.assertEqual(request.call_args.args[1], {"op": "lock"})
        release.assert_called_once_with("U")
        self.assertIn("LOCKED device=X", out.getvalue())

    def test_lock_that_fails_still_frees_the_iphone(self) -> None:
        import fast_device
        with mock.patch.object(fast_device, "resolve_device", return_value={"udid": "U", "name": "X"}), \
                mock.patch.object(fast_device, "preflight_device"), \
                mock.patch.object(fast_device, "start_server"), \
                mock.patch.object(fast_device, "request", return_value={"status": "fail", "error": "no pressLockButton"}), \
                mock.patch.object(fast_device, "release_runner") as release:
            with self.assertRaisesRegex(fast_device.FastDeviceError, "no pressLockButton"):
                fast_device.run_command(["lock"])
        release.assert_called_once_with("U")

    def run_do(self, *argv: str, reply: dict | None = None) -> tuple[mock.Mock, str]:
        import contextlib
        import io
        import fast_device
        reply = reply or {"status": "pass", "results": [], "labels": []}
        out = io.StringIO()
        with mock.patch.object(fast_device, "resolve_device", return_value={"udid": "U", "name": "X"}), \
                mock.patch.object(fast_device, "preflight_device"), \
                mock.patch.object(fast_device, "start_server"), \
                mock.patch.object(fast_device, "request", return_value=dict(reply)) as request, \
                tempfile.TemporaryDirectory() as raw, contextlib.redirect_stdout(out):
            fast_device.run_command(["do", *argv, "--out", raw])
        return request, out.getvalue()

    def test_do_expands_a_network_condition_and_remembers_it(self) -> None:
        request, out = self.run_do('{"type":"network_condition","profile":"3g"}', "--app", "com.example.app")
        payload = request.call_args.args[1]
        self.assertEqual(payload["op"], "actions")
        steps = payload["actions"]
        self.assertEqual(steps[0], {"type": "launch", "app": "com.apple.Preferences", "via": "network_condition"})
        self.assertIn({"type": "tap_label", "label": "3G", "element_type": "Cell", "app": "com.apple.Preferences",
                       "via": "network_condition"}, steps)
        self.assertEqual(steps[-2]["type"], "set_switch")
        self.assertIs(steps[-2]["on"], True)
        self.assertEqual(steps[-1], {"type": "activate", "app": "com.example.app", "via": "network_condition"})
        self.assertTrue(out.startswith("PASS actions=1 "), out)
        self.assertIn("conditions_on=network=3G", out)
        self.assertEqual(json.loads((self.cache / "conditions-U.json").read_text()), {"network": "3G"})

    def test_do_reports_a_failing_expanded_step_by_the_step_written(self) -> None:
        reply = {"status": "fail", "step": 6, "error": "timed out", "results": [{"step": 4, "optional_missing": True}],
                 "labels": []}
        _, out = self.run_do('[{"type":"wait","label":"A"},{"type":"low_power","on":true}]', reply=reply)
        self.assertIn("step=2 type=low_power (wait)", out)
        # Skipped navigation inside the expansion is the expansion's business, not a skipped step.
        self.assertNotIn("skipped_optional", out)

    def test_do_gives_requests_more_time_while_a_network_profile_is_on(self) -> None:
        request, _ = self.run_do('{"type":"wait","label":"A"}')
        normal = request.call_args.kwargs["timeout"]
        (self.cache / "conditions-U.json").write_text('{"network": "3G"}')
        request, _ = self.run_do('{"type":"wait","label":"A"}')
        self.assertEqual(request.call_args.kwargs["timeout"], normal * 5)

    def test_do_refuses_an_unknown_network_profile(self) -> None:
        import fast_device
        with self.assertRaisesRegex(fast_device.FastDeviceError, "Very Bad Network"):
            self.run_do('{"type":"network_condition","profile":"5G"}')

    def test_do_names_what_wait_change_saw(self) -> None:
        reply = {"status": "pass", "labels": [], "results": [{"step": 1, "from": "0 seconds|", "to": "2 seconds|"}]}
        _, out = self.run_do('[{"type":"wait_change","id":"t","timeout":60}]', reply=reply)
        self.assertIn('changed="0 seconds"→"2 seconds"', out)

    def test_do_names_skipped_optional_steps(self) -> None:
        reply = {"status": "pass", "labels": [],
                 "results": [{"step": 1, "optional_missing": True, "skipped": "timed out"}]}
        _, out = self.run_do('[{"type":"tap_label","label":"Not now","optional":true},{"type":"wait","label":"A"}]',
                             reply=reply)
        self.assertIn("skipped_optional=1", out)

    def test_do_writes_dumps_to_the_cache_not_the_working_directory(self) -> None:
        import fast_device
        reply = {"status": "pass", "labels": [], "results": [{"step": 1, "nodes": [{"label": "A"}]}]}
        out = io.StringIO()
        with mock.patch.object(fast_device, "resolve_device", return_value={"udid": "U", "name": "X"}), \
                mock.patch.object(fast_device, "preflight_device"), \
                mock.patch.object(fast_device, "start_server"), \
                mock.patch.object(fast_device, "request", return_value=reply), contextlib.redirect_stdout(out):
            fast_device.run_command(["do", '[{"type":"dump"}]'])
        self.assertTrue((self.cache / "do" / "U" / "step-01-ui.json").exists())

    def test_do_labels_changed_prints_only_the_difference(self) -> None:
        self.run_do('{"type":"wait","label":"A"}', reply={"status": "pass", "labels": ["A", "B"]})
        _, out = self.run_do('{"type":"wait","label":"A"}', "--labels", "changed",
                             reply={"status": "pass", "labels": ["A", "C"]})
        self.assertIn('labels_added=["C"] labels_gone=["B"]', out)
        self.assertNotIn("labels=[", out)
        _, quiet = self.run_do('{"type":"wait","label":"A"}', "--labels", "none",
                               reply={"status": "pass", "labels": ["A"]})
        self.assertNotIn("labels", quiet)

    def test_do_drives_the_app_a_log_capture_launched(self) -> None:
        import os
        import fast_applog
        (self.cache / "applog-U.json").write_text(json.dumps(
            {"pid": os.getpid(), "bundle_id": "com.example.app", "log": str(self.cache / "x.log"), "cursor": 0}))
        request, _ = self.run_do('{"type":"wait","label":"A"}')
        self.assertEqual(request.call_args.args[1]["action"]["app"], "com.example.app")
        self.assertIsNotNone(fast_applog.load(self.cache, "U"))

    def test_flow_switches_conditions_off_after_a_failure(self) -> None:
        import fast_device
        flow_report = {"status": "fail", "step": "09_set_switch", "error": "switch did not turn on", "results": []}
        replies = [flow_report, {"status": "pass", "results": [], "labels": []}]
        out, err = io.StringIO(), io.StringIO()
        with tempfile.TemporaryDirectory() as raw:
            flow = Path(raw) / "weak.json"
            flow.write_text(json.dumps({"version": 1, "app": {"bundle_id": "com.example.app"},
                                        "actions": [{"type": "network_condition", "profile": "Edge"},
                                                    {"type": "wait", "label": "Lyrics"}]}))
            device = {"udid": "U0000000", "name": "X", "os": "26.0", "connected": True}
            with mock.patch.object(fast_device, "resolve_device", return_value=device), \
                    mock.patch.object(fast_device, "preflight_device"), \
                    mock.patch.object(fast_device, "start_server"), \
                    mock.patch.object(fast_device, "server_alive", return_value=True), \
                    mock.patch.object(fast_device, "request", side_effect=replies) as request, \
                    contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
                code = fast_device.run_flow(fast_device.parse_flow_arguments([str(flow), "--artifacts-root", raw]))
        self.assertEqual(code, 1)
        cleanup = request.call_args_list[1].args[1]
        self.assertEqual(cleanup["op"], "actions")
        self.assertIs(cleanup["actions"][-2]["on"], False)
        self.assertEqual(cleanup["actions"][-1]["app"], "com.example.app")
        self.assertIn("step=01_network_condition (set_switch)", err.getvalue())
        self.assertIn("conditions_restored=network=Edge", err.getvalue())
        self.assertFalse((self.cache / "conditions-U0000000.json").exists())

    def test_flow_app_log_checks_expect_log_and_keeps_the_console_launch(self) -> None:
        import fast_device
        out, err = io.StringIO(), io.StringIO()
        with tempfile.TemporaryDirectory() as raw:
            flow = Path(raw) / "lyrics.json"
            flow.write_text(json.dumps({"version": 1, "app": {"bundle_id": "com.example.app"},
                                        "expect_log": ["song changed: .+"], "expect_no_log": ["not_authorized"],
                                        "actions": [{"type": "wait", "label": "Lyrics"}]}))
            device = {"udid": "U0000000", "name": "X", "os": "26.0", "connected": True}

            def fake_start(udid: str, bundle: str, log: Path) -> dict:
                log.write_text("Launched application with com.example.app bundle identifier.\n"
                               "[SpotifyEngine] skip next: wamp.error.not_authorized\n")
                return {}

            with mock.patch.object(fast_device, "resolve_device", return_value=device), \
                    mock.patch.object(fast_device, "preflight_device"), \
                    mock.patch.object(fast_device, "start_server"), \
                    mock.patch.object(fast_device, "server_alive", return_value=True), \
                    mock.patch.object(fast_device, "start_app_log", side_effect=fake_start), \
                    mock.patch.object(fast_device.fast_applog, "stop") as stop, \
                    mock.patch.object(fast_device, "request",
                                      return_value={"status": "pass", "results": [], "labels": []}) as request, \
                    contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
                code = fast_device.run_flow(fast_device.parse_flow_arguments([str(flow), "--artifacts-root", raw]))
        self.assertEqual(code, 1)
        self.assertIs(request.call_args.args[1]["flow"]["setup"]["launch"], False)
        stop.assert_called_once()
        self.assertIn("expect_log 'song changed: .+' never matched", err.getvalue())
        self.assertIn("expect_no_log 'not_authorized' matched", err.getvalue())
        self.assertIn("app_log=", err.getvalue())

    def test_stop_switches_conditions_off_first(self) -> None:
        import fast_device
        (self.cache / "conditions-U.json").write_text('{"low_power": true}')
        out = io.StringIO()
        with mock.patch.object(fast_device, "resolve_device", return_value={"udid": "U", "name": "X"}), \
                mock.patch.object(fast_device, "server_alive", return_value=True), \
                mock.patch.object(fast_device, "stop_server"), \
                mock.patch.object(fast_device, "request", return_value={"status": "pass"}) as request, \
                contextlib.redirect_stdout(out):
            fast_device.run_command(["stop"])
        self.assertIn({"type": "set_switch", "label": "Low Power Mode", "element_type": "Switch", "on": False,
                       "app": "com.apple.Preferences", "via": "low_power"}, request.call_args.args[1]["actions"])
        self.assertIn("STOPPED device=X conditions_restored=low_power=on", out.getvalue())

    def test_serve_installs_first_when_asked(self) -> None:
        import fast_device
        calls = []
        with mock.patch.object(fast_device, "resolve_device", return_value={"udid": "U", "name": "X"}), \
                mock.patch.object(fast_device, "preflight_device"), \
                mock.patch.object(fast_device, "install_app", side_effect=lambda *a: calls.append("install")), \
                mock.patch.object(fast_device, "start_server", side_effect=lambda *a: calls.append("serve")), \
                mock.patch.object(fast_device, "server_state_path", return_value=self.cache / "s.json"), \
                contextlib.redirect_stdout(io.StringIO()):
            (self.cache / "s.json").write_text('{"address": "fd00::1", "port": 1, "log": "l"}')
            fast_device.run_command(["serve", "--install", "/tmp/App.app"])
        self.assertEqual(calls, ["install", "serve"])

    def test_do_sends_only_the_prompt_labels_it_declares(self) -> None:
        request, _ = self.run_do('{"type":"wait","label":"A"}', "--prompt-labels", "Allow, Don’t Allow")
        self.assertEqual(request.call_args.args[1]["optional_permission_labels"], ["Allow", "Don’t Allow"])
        request, _ = self.run_do('{"type":"wait","label":"A"}', "--prompt-labels",
                                 '[{"title_contains":"track","tap":"Ask App Not to Track"},"Cancel"]')
        self.assertEqual(request.call_args.args[1]["optional_permission_labels"],
                         [{"title_contains": "track", "tap": "Ask App Not to Track"}, "Cancel"])
        request, _ = self.run_do('{"type":"wait","label":"A"}')
        self.assertNotIn("optional_permission_labels", request.call_args.args[1])

    def test_do_refuses_a_prompt_rule_without_a_button(self) -> None:
        import fast_device
        with self.assertRaisesRegex(fast_device.FastDeviceError, "tap"):
            self.run_do('{"type":"wait","label":"A"}', "--prompt-labels", '[{"title_contains":"track"}]')

    def test_do_line_names_each_dismissed_prompt_and_an_idle_wait_it_could_not_skip(self) -> None:
        reply = {"status": "pass", "results": [], "labels": [], "wait_for_idle": "unsupported",
                 "dismissed": [{"title": "Allow “App” to use your location?", "tapped": "Allow While Using App"}]}
        _, out = self.run_do('{"type":"wait","label":"A"}', "--no-idle-wait", reply=reply)
        self.assertIn("wait_for_idle=unsupported", out)
        self.assertIn('dismissed=["Allow “App” to use your location? → Allow While Using App"]', out)
        _, quiet = self.run_do('{"type":"wait","label":"A"}')
        self.assertNotIn("dismissed=", quiet)
        self.assertNotIn("wait_for_idle=", quiet)

    def test_flow_refuses_a_prompt_rule_without_a_title(self) -> None:
        import fast_device
        with self.assertRaisesRegex(fast_device.FastDeviceError, "title_contains"):
            fast_device.prepare_flow({"version": 1, "setup": {"optional_permission_labels": [{"tap": "Allow"}]}})

    def test_flow_line_names_each_dismissed_prompt(self) -> None:
        import contextlib
        import io
        import fast_device
        report = {"status": "pass", "results": [], "labels": [],
                  "dismissed": [{"title": "“App” Would Like to Send You Notifications", "tapped": "Allow"}]}
        out = io.StringIO()
        with tempfile.TemporaryDirectory() as raw:
            flow = Path(raw) / "notify.json"
            flow.write_text(json.dumps({"version": 1, "app": {"bundle_id": "com.example.app"}, "actions": []}))
            device = {"udid": "U0000000", "name": "X", "os": "26.0", "connected": True}
            with mock.patch.object(fast_device, "resolve_device", return_value=device), \
                    mock.patch.object(fast_device, "preflight_device"), \
                    mock.patch.object(fast_device, "server_alive", return_value=True), \
                    mock.patch.object(fast_device, "request", return_value=dict(report)), \
                    contextlib.redirect_stdout(out):
                fast_device.run_flow(fast_device.parse_flow_arguments([str(flow), "--artifacts-root", raw]))
        self.assertIn('dismissed=["“App” Would Like to Send You Notifications → Allow"]', out.getvalue())

    TRAIL = [{"screen": {"app": "com.example.app", "title": "Home", "nodes": [{"label": "Go", "type": "Button", "id": ""}]}},
             {"gesture": {"type": "tap_label", "label": "Go"}}]

    def test_do_records_the_response_trail(self) -> None:
        import fast_device
        reply = {"status": "pass", "results": [], "labels": ["Go"], "trail": self.TRAIL}
        with mock.patch.object(fast_device, "record") as record:
            _, out = self.run_do('{"type":"tap_label","label":"Go"}', reply=reply)
        record.assert_called_once_with(self.TRAIL, "device")
        self.assertTrue(out.startswith("PASS tap_label"))

    def test_do_without_trail_records_nothing(self) -> None:
        import fast_device
        err = io.StringIO()
        with mock.patch.object(fast_device, "record") as record, contextlib.redirect_stderr(err):
            _, out = self.run_do('{"type":"wait","label":"A"}')
        record.assert_not_called()
        self.assertEqual(out, "PASS wait labels=[]\n")
        self.assertEqual(err.getvalue(), "")

    def test_record_error_keeps_the_pass_line(self) -> None:
        import fast_device
        err = io.StringIO()
        reply = {"status": "pass", "results": [], "labels": [], "trail": self.TRAIL}
        with mock.patch.object(fast_device, "record", side_effect=OSError("disk full")), contextlib.redirect_stderr(err):
            _, out = self.run_do('{"type":"tap_label","label":"Go"}', reply=reply)
        self.assertTrue(out.startswith("PASS tap_label"))
        self.assertEqual(err.getvalue(), "map=not-saved (disk full)\n")

    def test_flow_records_the_report_trail_and_keeps_it_out_of_the_report(self) -> None:
        import fast_device
        report = {"status": "pass", "results": [], "labels": [], "trail": self.TRAIL}
        out = io.StringIO()
        with tempfile.TemporaryDirectory() as raw:
            flow = Path(raw) / "home.json"
            flow.write_text(json.dumps({"version": 1, "app": {"bundle_id": "com.example.app"}, "actions": []}))
            device = {"udid": "U0000000", "name": "X", "os": "26.0", "connected": True}
            with mock.patch.object(fast_device, "resolve_device", return_value=device), \
                    mock.patch.object(fast_device, "preflight_device"), \
                    mock.patch.object(fast_device, "server_alive", return_value=True), \
                    mock.patch.object(fast_device, "request", return_value=dict(report)), \
                    mock.patch.object(fast_device, "record") as record, contextlib.redirect_stdout(out):
                fast_device.run_flow(fast_device.parse_flow_arguments([str(flow), "--artifacts-root", raw, "--json"]))
            metrics = json.loads(next(Path(raw).rglob("metrics.json")).read_text())
        record.assert_called_once_with(self.TRAIL, "device")
        self.assertNotIn("trail", metrics)
        self.assertNotIn("trail", json.loads(out.getvalue()))

    RUNNER_LOG = """    t =    49.25s Set value of PickerWheel (Element at index 0) to 7
XCTExpectFailure: matcher accepted UI Automation Failure: Requested adjust to value '7' which is not one of the possible values 01, 02, 03 for the picker wheel "16 o’clock" PickerWheel
FlowRunner.swift:403: Expected failure in -[FastDeviceUITests.FlowRunner testServe]: Requested adjust to value '7' which is not one of the possible values 01, 02, 03 for the picker wheel "16 o’clock" PickerWheelReason: (set_picker value not on the wheel)
\t Executed 1 test, with 0 failures (0 unexpected) in 2.362 (2.364) seconds
"""

    def test_a_runner_that_ends_mid_request_says_why(self) -> None:
        import fast_device
        with tempfile.TemporaryDirectory() as raw:
            log = Path(raw) / "server.log"
            log.write_text(self.RUNNER_LOG)
            state = Path(raw) / "state.json"
            state.write_text(json.dumps({"pid": 4242, "address": "::1", "port": 1, "log": str(log)}))
            connection = mock.MagicMock()
            connection.__enter__.return_value.recv.return_value = b""
            with mock.patch.object(fast_device, "server_state_path", return_value=state), \
                    mock.patch.object(fast_device.socket, "create_connection", return_value=connection), \
                    mock.patch.object(fast_device, "kill_runners") as kill:
                with self.assertRaises(fast_device.FastDeviceError) as caught:
                    fast_device.request("U", {"op": "action"}, 5)
            # The xcodebuild that served this request lingers to collect diagnostics; it is ended,
            # by the same pattern `stop` uses (never a stored pid that may have been reused), so the
            # next request can start a runner instead of finding the iPhone busy.
            kill.assert_called_once_with("U")
            self.assertFalse(state.exists())
        message = str(caught.exception)
        self.assertIn("the runner ended", message)
        self.assertIn("Requested adjust to value '7' which is not one of the possible values 01, 02, 03", message)
        self.assertNotIn("PickerWheelReason", message)
        with tempfile.TemporaryDirectory() as raw:
            log = Path(raw) / "server.log"
            log.write_text("FlowRunner.swift:398: error: -[FastDeviceUITests.FlowRunner testServe] : Requested adjust to value '7'\n")
            self.assertEqual(fast_device.runner_end_reason(log), "Requested adjust to value '7'")
            self.assertEqual(fast_device.runner_end_reason(Path(raw) / "missing.log"), "")

    def test_request_timeout_uses_runtime_log_instead_of_a_traceback(self) -> None:
        import fast_device
        with tempfile.TemporaryDirectory() as raw:
            log = Path(raw) / "server.log"
            log.write_text("Rejecting automation session because Automation Mode is not enabled")
            state = Path(raw) / "state.json"
            state.write_text(json.dumps({"pid": 1, "address": "::1", "port": 1, "log": str(log)}))
            connection = mock.MagicMock()
            connection.__enter__.return_value.recv.side_effect = TimeoutError
            with mock.patch.object(fast_device, "server_state_path", return_value=state), \
                    mock.patch.object(fast_device.socket, "create_connection", return_value=connection):
                with self.assertRaisesRegex(fast_device.FastDeviceError, "Enable UI Automation"):
                    fast_device.request("U", {"op": "flow"}, 12)

    def test_a_serving_iphone_resolves_without_devicectl(self) -> None:
        import fast_device
        tester = {"udid": "00008030-AAAA", "name": "tester’s iPhone", "os": "26.7.1", "connected": True}
        other = {"udid": "00008101-BBBB", "name": "iPhone 12 purple", "os": "26.6", "connected": True}
        with tempfile.TemporaryDirectory() as raw:
            for device in (tester, other):
                (Path(raw) / f"server-{device['udid']}.json").write_text(json.dumps({"pid": 1, "device": device}))
            with mock.patch.object(fast_device, "CACHE_ROOT", Path(raw)), \
                    mock.patch.object(fast_device, "server_alive", return_value=True), \
                    mock.patch.object(fast_device, "physical_devices", side_effect=AssertionError("devicectl")):
                for requested in ("00008030-AAAA", "tester’s iPhone"):
                    self.assertEqual(fast_device.resolve_device(requested)["udid"], tester["udid"])
                with mock.patch.dict(fast_device.os.environ, {"FAST_DEVICE": "iPhone 12 purple"}):
                    self.assertEqual(fast_device.resolve_device(None)["udid"], other["udid"])
            # A part of a name may also match an iPhone that is not serving: only devicectl knows.
            with mock.patch.object(fast_device, "CACHE_ROOT", Path(raw)), \
                    mock.patch.object(fast_device, "server_alive", return_value=True), \
                    mock.patch.object(fast_device, "physical_devices", return_value=[tester, other]) as listed:
                self.assertEqual(fast_device.resolve_device("tester"), tester)
            listed.assert_called_once()
            # A runner that does not answer, or a name two cached iPhones share, asks devicectl.
            with mock.patch.object(fast_device, "CACHE_ROOT", Path(raw)), \
                    mock.patch.object(fast_device, "server_alive", return_value=False), \
                    mock.patch.object(fast_device, "physical_devices", return_value=[tester]) as listed:
                self.assertEqual(fast_device.resolve_device("tester"), tester)
            listed.assert_called_once()
            with mock.patch.object(fast_device, "CACHE_ROOT", Path(raw)), \
                    mock.patch.object(fast_device, "server_alive", return_value=True), \
                    mock.patch.object(fast_device, "physical_devices", return_value=[tester, other]) as listed:
                with self.assertRaises(fast_device.FastDeviceError):
                    fast_device.resolve_device("iPhone")
            listed.assert_called_once()

    def test_a_serving_iphone_is_not_pinged_twice_and_old_state_learns_its_device(self) -> None:
        import fast_device
        tester = {"udid": "00008030-AAAA", "name": "tester’s iPhone", "os": "26.7.1", "connected": True}
        with tempfile.TemporaryDirectory() as raw:
            state = Path(raw) / "server-00008030-AAAA.json"
            state.write_text(json.dumps({"pid": 1, "address": "::1", "port": 1}))
            with mock.patch.object(fast_device, "CACHE_ROOT", Path(raw)), \
                    mock.patch.object(fast_device, "server_alive", return_value=True) as alive:
                fast_device.start_server(dict(tester), rebuild=False)
                self.assertEqual(json.loads(state.read_text())["device"], tester)
                alive.reset_mock()
                fast_device.start_server({**tester, "serving": True}, rebuild=False)
                alive.assert_not_called()
                self.assertNotIn("serving", json.loads(state.read_text())["device"])

    def test_do_reports_bad_json_and_shapes_as_fail_lines(self) -> None:
        import fast_device
        for argument, message in (("{not json", "Expecting property name"), ('["a"]', "each action must be a JSON object"),
                                  ('{"type":"tap_label","label":"Go","expect":"Done"}', "expect must be a selector object")):
            with self.subTest(argument=argument), self.assertRaisesRegex(fast_device.FastDeviceError, message):
                self.run_do(argument)

    def test_a_locked_iphone_fails_fast_and_leaves_no_runner(self) -> None:
        import fast_device
        device = {"udid": "U", "name": "tester’s iPhone", "os": "26.7.1", "connected": True}
        with tempfile.TemporaryDirectory() as raw:
            log = Path(raw) / "server-U.log"

            def start(*args, **kwargs):
                log.write_text('Error Domain=com.apple.dt.deviceprep Code=-3 "Unlock tester’s iPhone to Continue" '
                               "NSLocalizedRecoverySuggestion=Xcode cannot launch FastDeviceUITests on tester’s iPhone "
                               "because the device is locked.\n")
                process = mock.Mock(pid=4242)
                process.poll.return_value = None
                return process
            with mock.patch.object(fast_device, "CACHE_ROOT", Path(raw)), \
                    mock.patch.object(fast_device, "server_alive", return_value=False), \
                    mock.patch.object(fast_device, "run", return_value=mock.Mock(returncode=1)), \
                    mock.patch.object(fast_device, "developer_dir_for", return_value="/Xcode"), \
                    mock.patch.object(fast_device, "pick_signing", return_value={}), \
                    mock.patch.object(fast_device, "build_runner", return_value=Path(raw) / "r.xctestrun"), \
                    mock.patch.object(fast_device.shutil, "copy"), \
                    mock.patch.object(fast_device, "tunnel_address", return_value="::1"), \
                    mock.patch.object(fast_device.subprocess, "Popen", side_effect=start) as popen, \
                    mock.patch.object(fast_device, "kill_runners") as kill, \
                    mock.patch.object(fast_device.time, "sleep"):
                started = time.perf_counter()
                with self.assertRaisesRegex(fast_device.FastDeviceError, "iPhone is locked: unlock it"):
                    fast_device.start_server(device, rebuild=False)
                self.assertLess(time.perf_counter() - started, 5)
            kill.assert_called_once_with("U")
            self.assertFalse((Path(raw) / "server-U.json").exists())

    def run_device_flow(self, *flags: str) -> tuple[mock.Mock, mock.Mock]:
        import fast_device
        report = {"status": "pass", "results": [], "labels": []}
        with tempfile.TemporaryDirectory() as raw:
            flow = Path(raw) / "f.json"
            flow.write_text(json.dumps({"version": 1, "app": {"bundle_id": "com.example.app"}, "actions": []}))
            device = {"udid": "U0000000", "name": "X", "os": "26.0", "connected": True}
            with mock.patch.object(fast_device, "resolve_device", return_value=device), \
                    mock.patch.object(fast_device, "preflight_device"), \
                    mock.patch.object(fast_device, "start_server") as start, \
                    mock.patch.object(fast_device, "server_alive", side_effect=lambda udid: start.called), \
                    mock.patch.object(fast_device, "request", return_value=dict(report)), \
                    mock.patch.object(fast_device, "run_one_shot", return_value=dict(report)) as one_shot, \
                    mock.patch.object(fast_device, "publish_recording", return_value=None), \
                    contextlib.redirect_stdout(io.StringIO()):
                fast_device.run_flow(fast_device.parse_flow_arguments([str(flow), "--artifacts-root", raw, *flags]))
        return start, one_shot

    def test_a_flow_starts_or_reuses_the_runner_unless_recording_or_one_shot(self) -> None:
        start, one_shot = self.run_device_flow()
        start.assert_called_once()
        one_shot.assert_not_called()
        for flag in ("--record", "--one-shot"):
            with self.subTest(flag=flag):
                start, one_shot = self.run_device_flow(flag)
                start.assert_not_called()
                one_shot.assert_called_once()

    def test_a_dead_runner_of_ours_is_cleared_but_a_live_or_foreign_one_is_busy(self) -> None:
        import fast_device
        device = {"udid": "U", "name": "tester’s iPhone", "os": "26.7.1", "connected": True}

        class Building(Exception):
            pass
        with tempfile.TemporaryDirectory() as raw:
            state = Path(raw) / "server-U.json"
            state.write_text(json.dumps({"pid": 4242}))
            old = time.time() - 600
            fast_device.os.utime(state, (old, old))
            pgrep = mock.Mock(returncode=0, stdout="4242\n")
            with mock.patch.object(fast_device, "CACHE_ROOT", Path(raw)), \
                    mock.patch.object(fast_device, "server_alive", return_value=False), \
                    mock.patch.object(fast_device, "run", return_value=pgrep), \
                    mock.patch.object(fast_device, "kill_runners") as kill, \
                    mock.patch.object(fast_device, "developer_dir_for", side_effect=Building):
                # Ours (the state file's pid), older than a start, and silent: a runner left behind.
                with self.assertRaises(Building):
                    fast_device.start_server(device, rebuild=False)
                kill.assert_called_once_with("U")
                # A process this state file does not name belongs to someone else.
                state.write_text(json.dumps({"pid": 1}))
                fast_device.os.utime(state, (old, old))
                with self.assertRaisesRegex(fast_device.FastDeviceError, "busy"):
                    fast_device.start_server(device, rebuild=False)
                # Ours but just written: maybe still starting for another agent; never killed.
                state.write_text(json.dumps({"pid": 4242}))
                kill.reset_mock()
                with self.assertRaisesRegex(fast_device.FastDeviceError, "busy"):
                    fast_device.start_server(device, rebuild=False)
                kill.assert_not_called()

    def test_the_runner_idles_out_after_five_minutes_by_default(self) -> None:
        import fast_device

        class Started(Exception):
            pass
        calls = []
        with tempfile.TemporaryDirectory() as raw, \
                mock.patch.object(fast_device, "CACHE_ROOT", Path(raw)), \
                mock.patch.object(fast_device, "server_alive", return_value=False), \
                mock.patch.object(fast_device, "run", side_effect=lambda args, **kw: calls.append(args) or mock.Mock(returncode=1)), \
                mock.patch.object(fast_device, "developer_dir_for", return_value="/X"), \
                mock.patch.object(fast_device, "pick_signing", return_value={}), \
                mock.patch.object(fast_device, "build_runner", return_value=Path(raw) / "r.xctestrun"), \
                mock.patch.object(fast_device.shutil, "copy"), \
                mock.patch.object(fast_device.subprocess, "Popen", side_effect=Started), \
                mock.patch.dict(fast_device.os.environ, {}, clear=False):
            fast_device.os.environ.pop("FAST_DEVICE_IDLE", None)
            with self.assertRaises(Started):
                fast_device.start_server({"udid": "U", "name": "X", "os": "26.0"}, rebuild=False)
        idle = [args for args in calls if any("FAST_IDLE" in str(part) for part in args)]
        self.assertIn("300", idle[0])

    GOOD_DETAILS = {"connectionProperties": {"pairingState": "paired", "tunnelState": "connected", "transportType": "wired"},
                    "deviceProperties": {"developerModeStatus": "enabled", "ddiServicesAvailable": True}}

    def run_check(self, details: dict, signing: object) -> tuple[int, str]:
        import fast_device
        device = {"udid": "U", "name": "tester’s iPhone", "os": "26.7.1", "connected": True}
        out = io.StringIO()
        with tempfile.TemporaryDirectory() as raw, \
                mock.patch.object(fast_device, "CACHE_ROOT", Path(raw)), \
                mock.patch.object(fast_device, "resolve_device", return_value=device), \
                mock.patch.object(fast_device, "device_details", return_value=details), \
                mock.patch.object(fast_device, "developer_dir_for", return_value="/Applications/Xcode.app/Contents/Developer"), \
                mock.patch.object(fast_device, "pick_signing", side_effect=[signing] if isinstance(signing, Exception) else None,
                                  return_value=signing), \
                mock.patch.object(fast_device, "runner_fingerprint", return_value="abc"), \
                mock.patch.object(fast_device, "server_alive", return_value=False), \
                contextlib.redirect_stdout(out):
            code = fast_device.run_command(["check", "--device", "tester"])
        return code, out.getvalue()

    def test_check_reports_a_ready_iphone(self) -> None:
        code, out = self.run_check(self.GOOD_DETAILS, {"name": "Dev Wildcard", "bundle_id": "*", "uuid": "u"})
        self.assertEqual(code, 0, out)
        for line in ("device=tester’s iPhone udid=U ios=26.7.1 transport=wired", "paired=yes", "connected=yes",
                     "developer_mode=enabled", "signing=Dev Wildcard (*)",
                     "runner=not built yet (the first run builds and signs it, 1–2 min)", "serving=no"):
            self.assertIn(line, out)
        self.assertTrue(out.rstrip().endswith("CHECK OK"), out)

    def test_check_lists_what_is_missing_with_the_fix(self) -> None:
        import fast_device
        details = {"connectionProperties": {"pairingState": "paired", "tunnelState": "disconnected", "transportType": "network"},
                   "deviceProperties": {"developerModeStatus": "disabled", "ddiServicesAvailable": False}}
        code, out = self.run_check(details, fast_device.FastDeviceError("no usable development profile for device U"))
        self.assertEqual(code, 1)
        self.assertIn("CHECK missing: connected, developer-mode, ddi, signing", out)
        self.assertIn("Developer Mode", out)
        self.assertIn("no usable development profile", out)

    def test_do_refuses_a_destructive_step_in_a_batch(self) -> None:
        import fast_device
        with self.assertRaisesRegex(fast_device.FastDeviceError, "step 2: 'Sign Out' looks destructive"):
            request, _ = self.run_do('[{"type":"tap_label","label":"Account"},{"type":"tap_label","label":"Sign Out"}]')

    def test_build_runner_uses_committed_xcodeproj_without_xcodegen(self) -> None:
        import fast_device
        calls: list[str] = []

        def fake_run(args, **kwargs):
            calls.append(args[0])
            if args[0] == "xcodebuild":
                products = Path(kwargs["cwd"]) / "dd/Build/Products"
                products.mkdir(parents=True)
                (products / "FastDevice_iphoneos.xctestrun").write_text("")
            return mock.Mock(returncode=0, stdout="", stderr="")

        with tempfile.TemporaryDirectory() as raw:
            src = Path(raw) / "src"
            (src / "UITests").mkdir(parents=True)
            (src / "project.yml").write_text("name: x\n")
            (src / "FastDeviceRunner.xcodeproj").mkdir()
            (src / "FastDeviceRunner.xcodeproj" / "project.pbxproj").write_text("v1")
            cache = Path(raw) / "cache"
            with mock.patch.object(fast_device, "RUNNER_SOURCE", src), mock.patch.object(fast_device, "CACHE_ROOT", cache), \
                    mock.patch.object(fast_device.shutil, "which", return_value=None), \
                    mock.patch.object(fast_device, "run", side_effect=fake_run), mock.patch.object(fast_device, "sign_runner"):
                before = fast_device.runner_fingerprint("/Xcode", {"uuid": "u"})
                xctestrun = fast_device.build_runner("/Xcode", {"uuid": "u"}, False)
                (src / "FastDeviceRunner.xcodeproj" / "project.pbxproj").write_text("v2")
                after = fast_device.runner_fingerprint("/Xcode", {"uuid": "u"})
            work = cache / xctestrun.relative_to(cache).parts[0]
            self.assertTrue((work / "FastDeviceRunner.xcodeproj" / "project.pbxproj").is_file())
        self.assertNotIn("xcodegen", calls)
        self.assertEqual(calls, ["xcodebuild"])
        self.assertNotEqual(before, after)


if __name__ == "__main__":
    unittest.main(verbosity=1)
