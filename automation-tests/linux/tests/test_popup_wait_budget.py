import json
from types import SimpleNamespace

import pytest

from al1s_terminal.execution import step_budget
from al1s_terminal.execution.maa_pipeline import MaaPipelineCompiler


@pytest.mark.parametrize("action_seconds", [2, 31])
def test_only_successful_popup_wait_extends_rule_deadline(tmp_path, monkeypatch, action_seconds):
    task = MaaPipelineCompiler(tmp_path).compile({
        "steps": [{"action": "wait", "seconds": 1, "timeout_seconds": 180}],
        "global_popups": [{
            "recognition_mode": "text", "text": "更新", "click_mode": "match_center",
            "wait_after_click_seconds": 180,
        }],
    })
    config = next(
        node["custom_action_param"]
        for node in task.pipeline.values()
        if node.get("custom_action") == step_budget.ACTION
        and node["custom_action_param"]["rule"]
    )
    now = 0.0

    def advance(seconds):
        nonlocal now
        now += seconds

    clock = step_budget.StepClock(now=lambda: now)
    clock.enter(config["key"])
    advance(4)
    monkeypatch.setattr(step_budget, "StepClock", lambda: clock)
    monkeypatch.setattr(step_budget, "time", SimpleNamespace(sleep=advance))
    handlers = {}

    def register(name, callback):
        handlers[name] = callback
        return True

    def click(*_):
        advance(action_seconds)
        return SimpleNamespace(success=True)

    monkeypatch.setattr(step_budget, "delegated_action", click)
    resource = SimpleNamespace(register_custom_recognition=register, register_custom_action=register)
    failures = []
    step_budget.register_step_budgets(resource, object, object, failures)
    context = SimpleNamespace(tasker=SimpleNamespace(stopping=False))
    result = handlers[step_budget.ACTION].run(
        context, SimpleNamespace(custom_action_param=json.dumps(config)),
    )

    if action_seconds < config["rule_budget"]:
        assert result and not failures
        assert now == pytest.approx(186)
        assert clock.remaining() == pytest.approx(28)
        clock.enter(config["key"])
        assert clock.remaining() == pytest.approx(176)
    else:
        assert not result
        assert now == 35
        assert failures == [{"error_type": "MaaIndependentRuleTimeout", "step_index": 0}]
