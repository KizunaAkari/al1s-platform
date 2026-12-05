package com.al1s.terminal.maa

import org.json.JSONObject
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class PopupWaitBudgetTest {
    @Test fun `popup wait extends the rule deadline after a successful click`() {
        var now = 0L
        val clock = StepBudgetClock { now }
        val budget = NativeBudgetHandler(clock, MaaEventProjection())
        val config = JSONObject("""{"key":"script:3","budget":180,"step_index":3,"rule":"update","rule_budget":30,"post_delay":20}""")
        clock.enter("script:3", 180.0)
        now = 4_000_000_000
        budget.enter(config)
        var clicked = false
        var checksAfterClick = 0
        val succeeded = budget.action(config, "Update", {
            if (clicked && ++checksAfterClick == 2) now += 15_000_000
            false
        }) {
            now += 29_995_000_000
            clicked = true
            true
        }

        assertTrue(succeeded)
        assertFalse(budget.fatal)
        assertEquals(0.010, clock.remaining(), 0.000001)
        clock.enter("script:3", 180.0)
        assertEquals(176.0, clock.remaining(), 0.000001)
    }

    @Test fun `rule action still fails if it runs out of budget before post wait`() {
        var now = 0L
        val budget = NativeBudgetHandler(StepBudgetClock { now }, MaaEventProjection())
        val config = JSONObject("""{"key":"script:3","budget":180,"step_index":3,"rule":"update","rule_budget":30,"post_delay":180000}""")
        budget.enter(config)

        assertFalse(budget.action(config, "Update", { false }) {
            now += 31_000_000_000
            true
        })
        assertTrue(budget.fatal)
    }

    @Test fun `image popup waits only after clicking the matched button`() {
        val script = JSONObject("""{
            "steps":[{"action":"wait","seconds":1}],
            "global_popups":[{
                "recognition_mode":"text","text":"update","click_mode":"image",
                "click_template_base64":"button","wait_after_click_seconds":180
            }]
        }""")
        val compiled = AndroidCompiledModule("Root", JSONObject(), mapOf(0 to "Step_000"))
        AndroidIndependentRulesPass.apply(compiled, script) { "button.png" }
        val rule = compiled.pipeline.getJSONObject("Global_0_ForStep_0")
        val click = compiled.pipeline.getJSONObject(rule.getJSONArray("next").getString(0))

        assertEquals(0, rule.optInt("post_delay"))
        assertEquals(180_000, click.getInt("post_delay"))
    }
}
