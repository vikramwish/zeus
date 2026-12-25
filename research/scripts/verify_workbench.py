#!/usr/bin/env python3
"""Verify the Zeus TR-01 interactive research workbench with Playwright."""

from __future__ import annotations

import argparse
import functools
import http.server
import socketserver
import threading
from pathlib import Path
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


def wait_for_scroll_settle(page, timeout_ms: int = 2000) -> None:
    """Wait until window.scrollY stops changing across animation frames."""
    page.evaluate(
        """(timeoutMs) => new Promise((resolve) => {
          const start = performance.now();
          let lastY = window.scrollY;
          let stableFrames = 0;
          function check() {
            const curY = window.scrollY;
            if (Math.abs(curY - lastY) < 0.5) {
              stableFrames += 1;
              if (stableFrames >= 4 || performance.now() - start >= timeoutMs) {
                resolve();
                return;
              }
            } else {
              stableFrames = 0;
              lastY = curY;
            }
            if (performance.now() - start >= timeoutMs) {
              resolve();
              return;
            }
            requestAnimationFrame(check);
          }
          requestAnimationFrame(check);
        })""",
        timeout_ms,
    )


def verify_sticky_strip_accessibility(page, label: str, viewport: dict[str, int]) -> None:
    """Verify anchor jumps, reverse Shift+Tab focus visibility, scrolled buttons, and short-viewport unsticking."""
    # 1. Verify --section-strip-height is synced to live .section-strip height
    strip_metrics = page.evaluate("""() => {
      const strip = document.querySelector('.section-strip');
      const rect = strip.getBoundingClientRect();
      const cssVar = getComputedStyle(document.documentElement).getPropertyValue('--section-strip-height').trim();
      return { height: Math.ceil(rect.height), cssVar };
    }""")
    assert strip_metrics["cssVar"] == f"{strip_metrics['height']}px", (
        f"{label}: expected --section-strip-height={strip_metrics['height']}px, got {strip_metrics['cssVar']!r}"
    )

    # 2. Verify all five .strip-link anchor jumps reveal target .section-num below .section-strip
    strip_links = page.locator(".section-strip .strip-link")
    link_count = strip_links.count()
    assert link_count == 5, f"{label}: expected 5 .strip-link anchors, found {link_count}"
    for idx in range(link_count):
        link = strip_links.nth(idx)
        href = link.get_attribute("href")
        assert href and href.startswith("#"), f"{label}: unexpected .strip-link href {href!r}"
        link.click()
        wait_for_scroll_settle(page)
        jump_info = page.evaluate(
            """(selector) => {
              const strip = document.querySelector('.section-strip').getBoundingClientRect();
              const section = document.querySelector(selector);
              const kicker = section.querySelector('.section-num').getBoundingClientRect();
              return {
                stripBottom: strip.bottom,
                kickerTop: kicker.top,
                kickerBottom: kicker.bottom,
                viewportHeight: window.innerHeight,
              };
            }""",
            href,
        )
        assert jump_info["kickerTop"] >= jump_info["stripBottom"] - 0.5, (
            f"{label}: anchor jump {href} obscured .section-num: {jump_info}"
        )
        assert jump_info["kickerBottom"] <= jump_info["viewportHeight"] + 0.5, (
            f"{label}: anchor jump {href} pushed .section-num below viewport: {jump_info}"
        )

    # 3. Verify reverse Shift+Tab from #plate-svg-link through #trials-tbody tr and Lab 03 UCB1 buttons
    page.locator("#plate-svg-link").scroll_into_view_if_needed()
    wait_for_scroll_settle(page)
    page.locator("#plate-svg-link").focus()
    wait_for_scroll_settle(page)

    seen_trial_rows: set[str] = set()
    seen_ucb_buttons: set[str] = set()
    target_ucb_ids = {"ucb-btn-infra", "ucb-btn-fail", "ucb-btn-pass"}

    for _ in range(80):
        page.keyboard.press("Shift+Tab")
        wait_for_scroll_settle(page, timeout_ms=800)
        focus_info = page.evaluate("""() => {
          const el = document.activeElement;
          if (!el || el === document.body) return null;
          const strip = document.querySelector('.section-strip');
          const stripRect = strip.getBoundingClientRect();
          const rect = el.getBoundingClientRect();
          return {
            tag: el.tagName.toLowerCase(),
            id: el.id || '',
            trialId: el.closest('tr[data-trial-id]')?.dataset.trialId || '',
            inStrip: strip.contains(el),
            top: rect.top,
            bottom: rect.bottom,
            height: rect.height,
            stripBottom: stripRect.bottom,
            stripPosition: getComputedStyle(strip).position,
          };
        }""")
        assert focus_info is not None, f"{label}: lost focus during reverse Shift+Tab"
        if not focus_info["inStrip"] and focus_info["stripPosition"] == "sticky":
            assert focus_info["top"] >= focus_info["stripBottom"] - 0.5, (
                f"{label}: focused element obscured by .section-strip during Shift+Tab: {focus_info}"
            )
        if focus_info["trialId"]:
            seen_trial_rows.add(focus_info["trialId"])
        if focus_info["id"] in target_ucb_ids:
            seen_ucb_buttons.add(focus_info["id"])
            exposed_height = focus_info["bottom"] - max(focus_info["top"], focus_info["stripBottom"])
            assert exposed_height >= 24.0, (
                f"{label}: #{focus_info['id']} exposed height {exposed_height:.1f}px < 24px: {focus_info}"
            )
        if seen_ucb_buttons == target_ucb_ids:
            break

    assert len(seen_trial_rows) == 14, (
        f"{label}: expected to traverse all 14 #trials-tbody rows via Shift+Tab, saw {len(seen_trial_rows)}"
    )
    assert seen_ucb_buttons == target_ucb_ids, (
        f"{label}: did not reach all UCB1 buttons via Shift+Tab, saw {seen_ucb_buttons}"
    )

    # 4. Verify scrolled visibility & >= 24px target size on UCB1 buttons
    for btn_id in ("ucb-btn-pass", "ucb-btn-fail", "ucb-btn-infra"):
        page.locator(f"#{btn_id}").scroll_into_view_if_needed()
        wait_for_scroll_settle(page)
        btn_info = page.evaluate(
            """(id) => {
              const strip = document.querySelector('.section-strip').getBoundingClientRect();
              const rect = document.getElementById(id).getBoundingClientRect();
              const exposedHeight = Math.max(0, rect.bottom - Math.max(rect.top, strip.bottom));
              return { top: rect.top, bottom: rect.bottom, width: rect.width, height: rect.height, stripBottom: strip.bottom, exposedHeight };
            }""",
            btn_id,
        )
        assert btn_info["top"] >= btn_info["stripBottom"] - 0.5, (
            f"{label}: #{btn_id} obscured by .section-strip after scroll: {btn_info}"
        )
        assert btn_info["width"] >= 24.0 and btn_info["exposedHeight"] >= 24.0, (
            f"{label}: #{btn_id} target size < 24x24px: {btn_info}"
        )

    # 5. Verify short viewport (max-height: 500px) unsticks .section-strip and sets --section-strip-height: 0px
    page.set_viewport_size({"width": viewport["width"], "height": 480})
    page.wait_for_timeout(100)
    short_info = page.evaluate("""() => {
      const strip = document.querySelector('.section-strip');
      return {
        position: getComputedStyle(strip).position,
        cssVar: getComputedStyle(document.documentElement).getPropertyValue('--section-strip-height').trim(),
      };
    }""")
    assert short_info["position"] == "static", f"{label}: expected static .section-strip at height 480px: {short_info}"
    assert short_info["cssVar"] == "0px", f"{label}: expected --section-strip-height=0px at height 480px: {short_info}"

    # Restore viewport and confirm sticky offset recovers
    page.set_viewport_size(viewport)
    page.wait_for_timeout(100)
    restored_info = page.evaluate("""() => {
      const strip = document.querySelector('.section-strip');
      return {
        position: getComputedStyle(strip).position,
        height: Math.ceil(strip.getBoundingClientRect().height),
        cssVar: getComputedStyle(document.documentElement).getPropertyValue('--section-strip-height').trim(),
      };
    }""")
    assert restored_info["position"] == "sticky", f"{label}: expected sticky .section-strip after restore: {restored_info}"
    assert restored_info["cssVar"] == f"{restored_info['height']}px", (
        f"{label}: expected restored --section-strip-height={restored_info['height']}px, got {restored_info['cssVar']!r}"
    )


def verify(screenshots_dir: Path | None) -> None:
    server, port = serve_repo(ROOT)
    url = f"http://127.0.0.1:{port}/research/index.html"
    try:
        with sync_playwright() as p:
            browser = p.chromium.launch()
            for label, viewport in [("desktop-1440", {"width": 1440, "height": 900}), ("mobile-390", {"width": 390, "height": 844})]:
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
                page.locator("#j-samples").fill("10")
                assert "insufficient_samples" in page.locator("#judge-decision").inner_text()
                page.locator("#j-samples").fill("42")
                assert "Rank" in page.locator("#judge-decision").inner_text()

                # Lab 4: Field trials search + no-match empty state + recovery
                page.locator("#trial-search").fill("NO_SUCH_TRIAL_999")
                assert not page.locator("#trials-empty").is_hidden(), f"{label}: empty state did not appear"
                page.locator("#trials-clear-btn").click()
                assert page.locator("#trials-tbody tr").count() == 14, f"{label}: expected 14 trials after clear"

                # Lab 5: Figure plate switching + SVG non-zero box
                page.locator("[data-plate-id='fig4']").click()
                box = page.locator("#plate-image").bounding_box()
                assert box and box["width"] > 200 and box["height"] > 100, f"{label}: plate image failed to render"
                page.locator("[data-plate-id='fig1']").click()

                # Sticky strip scroll padding, anchor jumps, reverse Shift+Tab, and short-viewport unsticking
                verify_sticky_strip_accessibility(page, label, viewport)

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
    parser.add_argument("--screenshots-dir", type=Path, default=None, help="Directory to write 1440px and 390px PNG captures.")
    args = parser.parse_args()
    verify(args.screenshots_dir)
    print("Workbench Playwright verification passed (1440px & 390px).")


if __name__ == "__main__":
    main()
