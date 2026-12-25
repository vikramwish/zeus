#!/usr/bin/env python3
"""Verify the Zeus TR-01 interactive research workbench with Playwright."""

from __future__ import annotations

import argparse
import functools
import http.server
import socketserver
import threading
from pathlib import Path
from axe_playwright_python.sync_playwright import Axe
from playwright.sync_api import sync_playwright

ROOT = Path(__file__).resolve().parents[2]


class QuietHandler(http.server.SimpleHTTPRequestHandler):
    def log_message(self, format: str, *args: object) -> None:  # noqa: A002
        return


def serve_repo(directory: Path):
    handler = functools.partial(QuietHandler, directory=str(directory))
    server = socketserver.ThreadingTCPServer(("127.0.0.1", 0), handler)
    port = server.server_address[1]
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    return server, port


def verify(screenshots_dir: Path | None) -> None:
    server, port = serve_repo(ROOT)
    url = f"http://127.0.0.1:{port}/research/index.html"
    try:
        with sync_playwright() as p:
            browser = p.chromium.launch()
            axe = Axe()
            for label, viewport in [
                ("desktop-1440", {"width": 1440, "height": 900}),
                ("mobile-390", {"width": 390, "height": 844}),
                ("reflow-320", {"width": 320, "height": 640}),
            ]:
                context = browser.new_context(viewport=viewport)
                page = context.new_page()
                console_errors: list[str] = []
                page_errors: list[str] = []
                failed_responses: list[str] = []

                page.on("console", lambda msg: console_errors.append(msg.text) if msg.type == "error" else None)
                page.on("pageerror", lambda err: page_errors.append(str(err)))
                page.on("response", lambda resp: failed_responses.append(f"{resp.status} {resp.url}") if resp.status >= 400 else None)

                page.goto(url, wait_until="networkidle")

                # Check horizontal overflow
                overflow_info = page.evaluate("""() => {
                  const vw = window.innerWidth;
                  const sw = document.documentElement.scrollWidth;
                  if (sw <= vw) return null;
                  const offenders = [];
                  for (const el of document.querySelectorAll('*')) {
                    const r = el.getBoundingClientRect();
                    if (r.right > vw + 1) {
                      offenders.push(`${el.tagName.toLowerCase()}#${el.id}.${el.className}: right=${Math.round(r.right)}`);
                      if (offenders.length >= 6) break;
                    }
                  }
                  return { vw, sw, offenders };
                }""")
                assert not overflow_info, f"{label}: horizontal overflow detected: {overflow_info}"

                # Lab 1: FIFO Scheduler interactions & empty validation state
                meta_tests_text = page.locator("#meta-tests").inner_text()
                assert "269" in meta_tests_text and "48 suites" in meta_tests_text, (
                    f"{label}: unexpected test summary {meta_tests_text!r}"
                )
                page.locator("[data-sched-k='2']").click()
                page.locator("#sched-durations").fill("")
                assert not page.locator("#sched-error").is_hidden(), f"{label}: empty scheduler error missing"
                page.locator("[data-sched-preset='failstop']").click()
                assert page.locator("#sched-error").is_hidden(), f"{label}: preset failed to recover scheduler"
                page.locator("[data-sched-preset='skewed']").click()

                # Accessibility semantics & keyboard scrolling for Gantt regions and UCB log
                for gantt_id, title_id, expected_name in [
                    ("#fifo-gantt", "fifo-gantt-title", "Work-Conserving FIFO Queue (run_tasks)"),
                    ("#barrier-gantt", "barrier-gantt-title", "Synchronous Wave Barrier (chunks(k))"),
                ]:
                    gantt = page.locator(gantt_id)
                    assert gantt.get_attribute("tabindex") == "0", f"{label}: {gantt_id} missing tabindex='0'"
                    assert gantt.get_attribute("role") == "region", f"{label}: {gantt_id} missing role='region'"
                    assert gantt.get_attribute("aria-labelledby") == title_id, (
                        f"{label}: {gantt_id} missing aria-labelledby='{title_id}'"
                    )
                    assert page.get_by_role("region", name=expected_name).count() == 1, (
                        f"{label}: accessible region {expected_name!r} not found"
                    )
                    if label == "mobile-390":
                        assert gantt.evaluate("el => el.scrollWidth > el.clientWidth"), (
                            f"{label}: {gantt_id} expected horizontal overflow"
                        )
                        gantt.focus()
                        page.keyboard.press("ArrowRight")
                        page.wait_for_function(
                            "selector => document.querySelector(selector).scrollLeft > 0",
                            arg=gantt_id,
                            timeout=2000,
                        )
                        scroll_left = gantt.evaluate("el => el.scrollLeft")
                        assert scroll_left > 0, (
                            f"{label}: {gantt_id} did not scroll right via keyboard (scrollLeft={scroll_left})"
                        )
                        gantt.evaluate("el => { el.scrollLeft = 0; }")

                ucb_log = page.locator("#ucb-log")
                assert ucb_log.get_attribute("tabindex") == "0", f"{label}: #ucb-log missing tabindex='0'"
                assert ucb_log.get_attribute("role") == "log", f"{label}: #ucb-log missing role='log'"
                assert ucb_log.get_attribute("aria-live") == "polite", f"{label}: #ucb-log missing aria-live='polite'"
                assert ucb_log.get_attribute("aria-label") == "UCB1 reward audit trace", (
                    f"{label}: #ucb-log missing aria-label"
                )
                assert page.get_by_role("log", name="UCB1 reward audit trace").count() == 1, (
                    f"{label}: accessible log 'UCB1 reward audit trace' not found"
                )

                # Lab 2: Scope isolation presets including failure & handoff >8 KiB
                for preset, expect_pass in [("caseAlias", False), ("ancestor", False), ("traversal", False), ("handoff", False), ("disjoint", True)]:
                    page.locator(f"[data-scope-preset='{preset}']").click()
                    verdict_cls = page.locator("#scope-verdict").get_attribute("class") or ""
                    if expect_pass:
                        assert "status-banner-pass" in verdict_cls, f"{label}: {preset} expected pass"
                    else:
                        assert "status-banner-fail" in verdict_cls, f"{label}: {preset} expected fail"

                # Lab 3: UCB1 & Zeus Judge
                before_ucb = page.locator("#ucb-score-direct").inner_text()
                page.locator("#ucb-btn-infra").click()
                assert page.locator("#ucb-score-direct").inner_text() == before_ucb, "infra error altered UCB score"
                page.locator("#ucb-btn-pass").click()
                assert page.locator("#ucb-score-direct").inner_text() != before_ucb

                # Populate #ucb-log until it overflows, verify ArrowDown keyboard scroll and axe-core rules
                for _ in range(6):
                    page.locator("#ucb-btn-infra").click()
                if not ucb_log.evaluate("el => el.scrollHeight > el.clientHeight"):
                    ucb_log.evaluate(
                        """el => {
                          const lines = (el.textContent || '').split('\\n').filter(Boolean);
                          const maxExtraLines = 50;
                          for (let i = 0; i < maxExtraLines && el.scrollHeight <= el.clientHeight; i += 1) {
                            lines.push(`[audit] trace_entry=${lines.length + 1} arm=Direct -> reward_recorded=false`);
                            el.textContent = lines.join('\\n');
                          }
                        }"""
                    )
                ucb_dims = ucb_log.evaluate(
                    "el => ({ scrollHeight: el.scrollHeight, clientHeight: el.clientHeight })"
                )
                assert ucb_dims["scrollHeight"] > ucb_dims["clientHeight"], (
                    f"{label}: #ucb-log expected vertical overflow "
                    f"(scrollHeight={ucb_dims['scrollHeight']}, clientHeight={ucb_dims['clientHeight']})"
                )
                ucb_log.evaluate("el => { el.scrollTop = 0; }")
                ucb_log.focus()
                page.keyboard.press("ArrowDown")
                page.wait_for_function(
                    "() => document.querySelector('#ucb-log').scrollTop > 0",
                    timeout=2000,
                )
                scroll_top = ucb_log.evaluate("el => el.scrollTop")
                assert scroll_top > 0, (
                    f"{label}: #ucb-log did not scroll down via keyboard (scrollTop={scroll_top})"
                )

                axe_results = axe.run(
                    page,
                    options={
                        "runOnly": {
                            "type": "rule",
                            "values": ["scrollable-region-focusable", "aria-prohibited-attr"],
                        }
                    },
                )
                violations = axe_results.response.get("violations", [])
                assert not violations, f"{label}: axe-core violations: {violations}"

                page.locator("#j-samples").fill("10")
                assert "insufficient_samples" in page.locator("#judge-decision").inner_text()
                page.locator("#j-samples").fill("42")
                assert "Rank" in page.locator("#judge-decision").inner_text()

                # Lab 4: Field trials semantics, keyboard focus retention, search + empty state + recovery
                caption_text = page.locator("#trials-table caption").inner_text().strip()
                assert caption_text, f"{label}: #trials-table caption is missing or empty"
                assert page.locator("#trials-table thead th[scope='col']").count() == 9, (
                    f"{label}: expected 9 th[scope='col'] headers in #trials-table"
                )

                first_row = page.locator("#trials-tbody tr:first-child")
                first_btn = first_row.locator("button.trial-select-btn")
                second_row = page.locator("#trials-tbody tr:nth-child(2)")
                second_btn = second_row.locator("button.trial-select-btn")

                first_btn.focus()
                page.keyboard.press("Enter")
                active_after_enter = page.evaluate(
                    "() => ({ tag: document.activeElement?.tagName, text: document.activeElement?.textContent?.trim() })"
                )
                assert active_after_enter == {"tag": "BUTTON", "text": "T01"}, (
                    f"{label}: Enter dropped focus from T01 button: {active_after_enter}"
                )
                assert first_btn.get_attribute("aria-pressed") == "true", f"{label}: T01 aria-pressed not true"
                assert first_row.get_attribute("data-selected") == "true", f"{label}: T01 data-selected not true"
                assert "T01" in page.locator("#trial-detail").inner_text(), f"{label}: #trial-detail did not update to T01"

                second_btn.focus()
                page.keyboard.press("Space")
                active_after_space = page.evaluate(
                    "() => ({ tag: document.activeElement?.tagName, text: document.activeElement?.textContent?.trim() })"
                )
                assert active_after_space == {"tag": "BUTTON", "text": "T02"}, (
                    f"{label}: Space dropped focus from T02 button: {active_after_space}"
                )
                assert second_btn.get_attribute("aria-pressed") == "true", f"{label}: T02 aria-pressed not true"
                assert first_btn.get_attribute("aria-pressed") == "false", f"{label}: T01 aria-pressed did not reset"
                assert second_row.get_attribute("data-selected") == "true", f"{label}: T02 data-selected not true"
                assert first_row.get_attribute("data-selected") == "false", f"{label}: T01 data-selected did not reset"
                assert "T02" in page.locator("#trial-detail").inner_text(), f"{label}: #trial-detail did not update to T02"

                # Pointer click on a non-button cell still selects the row cleanly
                third_row = page.locator("#trials-tbody tr:nth-child(3)")
                third_row.locator("td:nth-child(2)").click()
                assert third_row.locator("button.trial-select-btn").get_attribute("aria-pressed") == "true", (
                    f"{label}: clicking row cell did not select T03"
                )
                assert "T03" in page.locator("#trial-detail").inner_text(), f"{label}: #trial-detail did not update to T03"

                page.locator("#trial-search").fill("NO_SUCH_TRIAL_999")
                assert not page.locator("#trials-empty").is_hidden(), f"{label}: empty state did not appear"
                page.locator("#trials-clear-btn").click()
                assert page.locator("#trials-tbody tr").count() == 14, f"{label}: expected 14 trials after clear"

                # Lab 5: Figure plate switching + WAI-ARIA tabs + SVG non-zero box
                def assert_plate_tab_state(expected_idx: int, check_focus: bool = False) -> None:
                    state = page.evaluate("""() => {
                      const tabs = Array.from(document.querySelectorAll('#plate-tabs [role="tab"]'));
                      const panel = document.getElementById('plate-tabpanel');
                      return {
                        tabs: tabs.map((t) => ({
                          id: t.id,
                          ariaControls: t.getAttribute('aria-controls'),
                          ariaSelected: t.getAttribute('aria-selected'),
                          tabindex: t.getAttribute('tabindex'),
                        })),
                        panel: panel ? {
                          role: panel.getAttribute('role'),
                          tabindex: panel.getAttribute('tabindex'),
                          ariaLabelledby: panel.getAttribute('aria-labelledby'),
                        } : null,
                        activeId: document.activeElement ? document.activeElement.id : null,
                      };
                    }""")
                    tabs = state["tabs"]
                    panel = state["panel"]
                    assert len(tabs) == 8, f"{label}: expected 8 plate tabs, got {len(tabs)}"
                    expected_id = f"plate-tab-{expected_idx}"
                    for idx, tab in enumerate(tabs):
                        assert tab["id"] == f"plate-tab-{idx}", f"{label}: unexpected tab id {tab['id']!r}"
                        assert tab["ariaControls"] == "plate-tabpanel", f"{label}: tab {idx} missing aria-controls"
                        if idx == expected_idx:
                            assert tab["ariaSelected"] == "true", f"{label}: tab {idx} expected aria-selected=true"
                            assert tab["tabindex"] == "0", f"{label}: tab {idx} expected tabindex=0"
                        else:
                            assert tab["ariaSelected"] == "false", f"{label}: tab {idx} expected aria-selected=false"
                            assert tab["tabindex"] == "-1", f"{label}: tab {idx} expected tabindex=-1"
                    assert panel is not None, f"{label}: #plate-tabpanel missing"
                    assert panel["role"] == "tabpanel", f"{label}: #plate-tabpanel missing role=tabpanel"
                    assert panel["tabindex"] == "0", f"{label}: #plate-tabpanel missing tabindex=0"
                    assert panel["ariaLabelledby"] == expected_id, (
                        f"{label}: #plate-tabpanel aria-labelledby={panel['ariaLabelledby']!r}, expected {expected_id!r}"
                    )
                    if check_focus:
                        assert state["activeId"] == expected_id, (
                            f"{label}: expected focus on {expected_id!r}, got {state['activeId']!r}"
                        )

                assert_plate_tab_state(0)
                page.locator("[data-plate-id='fig4']").click()
                assert_plate_tab_state(3)
                box = page.locator("#plate-image").bounding_box()
                assert box and box["width"] > 200 and box["height"] > 100, f"{label}: plate image failed to render"

                page.locator("#plate-tab-3").focus()
                page.keyboard.press("End")
                assert_plate_tab_state(7, check_focus=True)
                page.keyboard.press("Home")
                assert_plate_tab_state(0, check_focus=True)
                page.keyboard.press("ArrowRight")
                assert_plate_tab_state(1, check_focus=True)
                page.keyboard.press("ArrowLeft")
                assert_plate_tab_state(0, check_focus=True)

                page.locator("[data-plate-id='fig1']").click()
                assert_plate_tab_state(0)

                if screenshots_dir is not None:
                    screenshots_dir.mkdir(parents=True, exist_ok=True)
                    page.evaluate("window.scrollTo(0, 0)")
                    page.screenshot(path=str(screenshots_dir / f"research-{label}.png"), full_page=True)

                assert not console_errors, f"{label} console errors: {console_errors}"
                assert not page_errors, f"{label} page errors: {page_errors}"
                assert not failed_responses, f"{label} failed HTTP responses: {failed_responses}"
                context.close()
            browser.close()
    finally:
        server.shutdown()


def main() -> None:
    parser = argparse.ArgumentParser(description="Verify research/index.html with Playwright.")
    parser.add_argument("--screenshots-dir", type=Path, default=None, help="Directory to write 1440px, 390px, and 320px PNG captures.")
    args = parser.parse_args()
    verify(args.screenshots_dir)
    print("Workbench Playwright verification passed (1440px, 390px & 320px).")


if __name__ == "__main__":
    main()
