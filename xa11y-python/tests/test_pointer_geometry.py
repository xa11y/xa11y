"""Input geometry through the real binding, without a desktop or input events."""

import pytest
import xa11y
from xa11y._native import _make_test_app, _make_test_input


def test_literal_target_has_plain_structured_geometry():
    with pytest.raises(xa11y.InvalidActionDataError) as caught:
        _make_test_input().click((500, 500))
    error = caught.value
    assert error.delivery == "not_delivered"
    geometry = error.pointer_target
    assert geometry["point"] == {"x": 500, "y": 500}
    assert geometry["checked_point"] == geometry["point"]
    assert geometry["element_bounds"] is None
    assert geometry["anchor"] is None
    assert geometry["coordinate_space"] == "mock desktop pixels"
    assert geometry["displays"][0] == {"x": 0, "y": 0, "width": 100, "height": 100}
    assert geometry["omitted_displays"] == 0


def test_computed_points_stay_inside_half_open_display_edges():
    simulator = _make_test_input()
    simulator.click((98 + 3 / 2, 97 + 5 / 2))
    start, end = (-5, -5), (0, 0)
    simulator.drag(start, tuple(a + (b - a) * 0.95 for a, b in zip(start, end)))
    with pytest.raises(xa11y.InvalidActionDataError) as caught:
        simulator.click((-100.25, -0.25))
    assert caught.value.pointer_target["point"] == {"x": -101, "y": -1}


@pytest.mark.parametrize("coordinate", [float("nan"), float("inf"), 2**31, -(2**31) - 1])
def test_computed_points_reject_invalid_coordinates(coordinate):
    with pytest.raises(xa11y.InvalidActionDataError, match="target x") as caught:
        _make_test_input().move_to((coordinate, 0))
    assert caught.value.delivery == "not_delivered"


def test_element_anchor_survives_lowering_and_error_projection():
    element = _make_test_app().locator('button[name="Back"]').element()
    bounds = element.bounds
    with pytest.raises(xa11y.InvalidActionDataError) as caught:
        _make_test_input().click(element, anchor=(3, 4), held=["Shift"])
    geometry = caught.value.pointer_target
    assert geometry["element_bounds"] == {
        "x": bounds.x,
        "y": bounds.y,
        "width": bounds.width,
        "height": bounds.height,
    }
    assert geometry["point"] == {"x": bounds.x + 3, "y": bounds.y + 4}
    assert geometry["anchor"] == {"offset": {"dx": 3, "dy": 4}}
    assert caught.value.delivery == "not_delivered"


def test_drag_reports_the_invalid_end_element_not_the_raw_start():
    element = _make_test_app().locator('button[name="Back"]').element()
    with pytest.raises(xa11y.InvalidActionDataError) as caught:
        _make_test_input().drag((5, 5), element, held=["Shift"])
    geometry = caught.value.pointer_target
    assert geometry["element_bounds"]["x"] == element.bounds.x
    assert geometry["anchor"] == "center"
    assert geometry["point"]["x"] == element.bounds.x + element.bounds.width // 2


@pytest.mark.parametrize("method", ["double_click", "right_click", "move_to", "scroll"])
def test_all_point_paths_refuse_an_off_display_target(method):
    with pytest.raises(xa11y.InvalidActionDataError) as caught:
        getattr(_make_test_input(), method)((500, 500))
    assert caught.value.pointer_target["point"] == {"x": 500, "y": 500}


def test_captured_move_and_release_remain_possible():
    simulator = _make_test_input()
    simulator.mouse_down()
    try:
        simulator.move_to((500, 500))
        with pytest.raises(xa11y.InvalidActionDataError):
            simulator.click((500, 500))
    finally:
        simulator.mouse_up()
    with pytest.raises(xa11y.InvalidActionDataError):
        simulator.move_to((500, 500))


def test_zero_click_count_is_a_noop_and_negative_monitor_is_valid():
    simulator = _make_test_input()
    simulator.click((500, 500), count=0, held=["Shift"])
    simulator.click((-50, -50))


def test_off_display_is_invalid_action_data_not_a_selector_miss():
    with pytest.raises(xa11y.InvalidActionDataError) as caught:
        _make_test_input().click((500, 500))
    assert not isinstance(caught.value, xa11y.SelectorNotMatchedError)
    assert "pointer target (500, 500) is not on any display" in str(caught.value)
    assert caught.value.pointer_target["display_source"] is None


def test_other_invalid_action_data_has_no_pointer_target():
    with pytest.raises(xa11y.InvalidActionDataError) as caught:
        _make_test_app().locator("button").nth(0)
    assert caught.value.pointer_target is None
