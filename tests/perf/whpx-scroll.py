#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Align Firefox scroll reports with WinUI frames and optional WHPX samples.

A Guest monitor has no Hosted vCPU profile. With --frames alone, align
against the page time origin and omit all pause and vCPU statistics.

For legacy profiles use the original Windows file's last write time. New
profiles record their UTC origin. Page and host wall clocks must agree.
Pass totals use whole intervals inside the pass. For the longest callback gap
we also report the enclosing samples, which can include time outside the gap.
Concurrent timers overlap. For fully loaded pages the image timings match
the resource response and decode completion by name across both passes.
"""
import argparse
import json
import math
from pathlib import Path
from statistics import median

OPERATIONS = (
    "run", "full_handoff", "get_xsave", "admission", "pf_table_wait",
    "pf_install_wait", "pf_install_race", "pf_race_hit", "pf_slow", "pf_fast",
    "pf_export", "import_wait", "import_window_wait", "import_window_reuse",
    "import_window_fallback", "map_import_window", "unmap_import_window",
    "map", "map_storage_imported", "unmap", "mm_pause", "shared_pages_examined",
    "sync_write_refresh", "sync_write_time",
)


def image_timings(report):
    """Match Resource Timing responseEnd to decode() completion by PNG number.

    This includes scheduling of the promise callback. The server and browser
    may process data before responseEnd. It does not measure decoder CPU time.
    """
    ends = {name: end for name, end in report["requests"]}
    decoded = {f"{index}.png": end for index, end in report["decoded"]}
    if (not report["valid"] or not ends or ends.keys() != decoded.keys()
            or len(ends) != len(report["requests"]) or len(decoded) != len(report["decoded"])
            or len(ends) != report["requested"]):
        raise ValueError("expected one response and decode per requested PNG")
    delays = sorted(decoded[name] - end for name, end in ends.items())
    first = report["passes"][0]
    return {
        "first_decode_ms": min(decoded.values()),
        "first_decoded": first["after"] - first["before"],
        "first_per_second": (first["after"] - first["before"]) * 1000 / first["frames"][-1],
        "response_to_decode_median_ms": median(delays),
        "response_to_decode_p95_ms": delays[math.ceil(.95 * len(delays)) - 1],
    }


def covered(spans, start, end):
    """Wall time in the union of half-open intervals, clipped to this window."""
    total, cursor = 0, start
    for left, right in sorted(spans):
        if left >= end:
            break
        total += max(0, min(end, right) - max(cursor, left))
        cursor = max(cursor, right)
    return total


def frame_timeline(events, origin, results, window_id, phases, pauses, image_waits=None):
    # Use the same window for both passes. Never pool multiple HWNDs, even
    # if one contributes most of the frame traffic.
    rows = []
    scenes = []
    seen = set()
    begin, finish = results[0]["pass_ns"][0], results[-1]["pass_ns"][1]
    for event in events:
        if event["kind"] != "frame":
            continue
        queued = event["queued_us"] * 1000 - origin
        delivered = event["delivered_us"] * 1000 - origin
        scene = event.get("scene")
        submitted = scene["submitted_us"] * 1000 - origin if scene else queued
        if delivered < begin or min(queued, submitted) >= finish:
            continue
        if window_id is not None and event["window"] != window_id:
            continue
        if event["sequence"] in seen:
            raise ValueError("duplicate frame sequence")
        seen.add(event["sequence"])
        if not event["presented"]:
            continue
        timing = event["timing"]
        if not timing:
            raise ValueError("missing WinUI timing")
        apply = timing["apply_us"] * 1000 - origin
        ack = timing["ack_us"] * 1000 - origin
        if not queued <= apply <= ack <= delivered:
            raise ValueError("frame timestamps out of order")
        if scene:
            if scene["revision"] != event["revision"]:
                raise ValueError("scene and frame revisions differ")
            ready = scene["ready_us"] * 1000 - origin
            published = scene["published_us"] * 1000 - origin
            picked = event["picked_us"] * 1000 - origin
            if not submitted <= ready <= published <= picked <= queued:
                raise ValueError("scene timestamps out of order")
            scenes.append((submitted, ready, published, picked, queued, ack, scene["gpu_submission"]))
        rows.append((queued, apply, ack, delivered, timing["software"],
                     submitted if scene else None, event["window"]))
    if len({row[-1] for row in rows}) != 1:
        raise ValueError("expected a single active presenter window, specify --window")

    stages = ("submit_to_ready", "ready_to_publish", "publish_to_pickup", "pickup_to_queue")
    before_queue = [(r[0], r[4]) for r in scenes]
    in_flight = [(r[0], r[3]) for r in rows]

    def interval(start, end):
        acks = sorted(row[2] for row in rows if start <= row[2] < end)
        stats = {
            "queued": sum(start <= r[0] < end for r in rows),
            "acks": len(acks),
            "max_silence_ns": max(b - a for a, b in zip([start] + acks, acks + [end])),
            "in_flight_ns": covered(((r[0], r[3]) for r in rows), start, end),
            "applying_ns": covered(((r[1], r[2]) for r in rows), start, end),
        }
        if scenes:
            # Clip the full spans, including frames queued after a gap or pass.
            # A newer image may be pending while an older frame is in flight.
            stats["submissions"] = sum(start <= r[0] < end for r in scenes)
            stats["before_queue_ns"] = covered(before_queue, start, end)
            for i, label in enumerate(stages):
                stats[label + "_ns"] = covered(((r[i], r[i+1]) for r in scenes), start, end)
            if pauses is not None:
                stats["outside_all_ns"] = end - start - covered(
                    pauses + in_flight + before_queue, start, end)
        return stats

    for result, phase in zip(results, phases):
        start, end = result["pass_ns"]
        active = [r for r in rows if start <= r[2] < end]
        if not active:
            raise ValueError("no timed presentations in pass")
        result["presentation"] = {
            "window": rows[0][-1],
            **interval(start, end),
            "software": sum(r[4] for r in active),
            "ack_hz": len(active) * 1e9 / (end - start),
            "in_longest_gap": interval(*result["longest_gap_ns"]),
        }
        # Complete inter-ack intervals only. max_silence_ns above also
        # includes the leading and trailing partial intervals.
        acks = sorted(r[2] for r in active)
        gaps = sorted(b - a for a, b in zip(acks, acks[1:]))
        if gaps:
            result["presentation"].update(
                ack_interval_p95_ns=gaps[math.ceil(.95 * len(gaps)) - 1],
                ack_gaps_over_500ms=sum(g > 500_000_000 for g in gaps))
        if len(rows) == len(scenes):
            # Only complete inter-ack gaps. Clip the next acknowledged scene
            # at the previous ack. Another submitted scene can overlap either
            # boundary, so also report time outside *all* observed scenes.
            ordered = sorted(active, key=lambda r: r[2])
            spans = [(r[5], r[2]) for r in rows]
            stalls = []
            for previous, current in zip(ordered, ordered[1:]):
                left, right = previous[2], current[2]
                if right - left < 100_000_000:
                    continue
                stalls.append(dict(gap_ns=[left, right],
                                   before_next_submit_ns=max(0, current[5] - left),
                                   outside_scenes_ns=right - left - covered(spans, left, right)))
            result["presentation"]["ack_gaps_at_least_100ms"] = stalls
        for i, label in enumerate(("queue_to_apply", "apply_to_ack", "ack_to_delivery")):
            times = sorted(r[i + 1] - r[i] for r in active)
            result["presentation"][label + "_p95_ns"] = times[math.ceil(.95 * len(times)) - 1]
        if scenes:
            measured = [r for r in scenes if start <= r[5] < end]
            result["presentation"]["timed_scenes"] = len(measured)
            result["presentation"]["gpu_submissions"] = sum(r[6] for r in measured)
            if measured:
                for i, label in enumerate(stages):
                    times = sorted(r[i + 1] - r[i] for r in measured)
                    result["presentation"][label + "_p95_ns"] = times[math.ceil(.95 * len(times)) - 1]
        long_gaps = []
        frames = phase["frames"]
        for a, b in zip([0] + frames, frames):
            if b - a <= 500:
                continue
            left = start + round(a * 1_000_000)
            right = start + round(b * 1_000_000)
            long_gaps.append({
                "gap_ns": [left, right],
                **interval(left, right),
            })
            if pauses is not None:
                long_gaps[-1].update(
                    pause_union_ns=covered(pauses, left, right),
                    outside_both_ns=right - left - covered(pauses + in_flight, left, right))
            if image_waits is not None:
                gap = long_gaps[-1]
                gap["response_to_decode_ns"] = covered(image_waits, left, right)
                if pauses is not None:
                    gap["outside_including_images_ns"] = right - left - covered(
                        pauses + in_flight + before_queue + image_waits, left, right)
        result["presentation"]["gaps_over_500ms"] = long_gaps


def wheel_timings(report, events, window_id=None, samples=None):
    """Bound responses by the next action. Keep ordinary ack correlation
    separate from a verified color change in the composed swapchain image.
    Neither gives the time light reached the observer.
    """
    actions = report["actions_us"]
    if not report["valid"] or not actions or len(actions) != len(report["wheels"]):
        raise ValueError("expected one trusted wheel event per action")
    rows = [r for r in events if r["kind"] == "frame" and r["presented"]
            and actions[0][0] <= r["queued_us"] < actions[-1][1] + 750_000
            and (window_id is None or r["window"] == window_id)]
    if len({r["window"] for r in rows}) != 1:
        raise ValueError("expected one active wheel probe window")
    window = rows[0]["window"]
    markers = []
    for row in events:
        if row["kind"] != "frame" or row["window"] != window or not row["presented"]:
            continue
        timing = row.get("timing") or {}
        if timing.get("marker") is None or timing["software"]:
            continue
        if (timing["marker"] not in (0, 1, 2)
                or not row["queued_us"] <= timing["apply_us"] <= timing["ack_us"] <= row["delivered_us"]
                or (markers and markers[-1]["sequence"] >= row["sequence"])):
            raise ValueError("invalid color probe history")
        markers.append(row)
    result = []
    for i, ((sent, returned), (event, callback)) in enumerate(zip(actions, report["wheels"])):
        stop = actions[i + 1][0] if i + 1 < len(actions) else returned + 750_000
        dom = round((report["origin"] + event) * 1000)
        raf = round((report["origin"] + callback) * 1000)
        if not (sent <= returned < stop and sent - 1000 <= dom <= raf < stop):
            raise ValueError("ambiguous wheel timing or unsynchronized clocks")
        later = [r["timing"]["ack_us"] for r in rows
                 if raf <= r["queued_us"] <= r["timing"]["ack_us"] < stop]
        result.append({"dom_us": dom - sent, "raf_us": raf - sent,
                       "next_ack_us": min(later) - sent if later else None})
        if markers:
            # Blue is the initial control. Every trusted event flips the
            # entire background. Require the previous color before the
            # command so a missing event cannot reuse a stale image.
            control = 1 + i % 2
            prior = next((m for m in reversed(markers) if m["timing"]["ack_us"] < sent), None)
            result[-1]["marker_ack_us"] = None
            if prior is None or prior["timing"]["marker"] != control:
                continue
            change = next((m for m in markers if sent <= m["timing"]["ack_us"] < stop
                           and m["timing"]["marker"] != control), None)
            if not change or change["timing"]["marker"] != 3 - control:
                continue
            submitted = (change.get("scene") or {}).get("submitted_us")
            if not max(sent, dom - 1000) <= (submitted or change["queued_us"]) <= change["queued_us"]:
                continue
            result[-1].update(marker_sequence=change["sequence"],
                              marker_ack_us=change["timing"]["ack_us"] - sent)
            if submitted:
                result[-1]["marker_submit_us"] = submitted - sent
    if samples is not None:
        origin, elapsed, pauses = profile_timeline(samples)
        if any(s["pause_lost"] for s in samples):
            raise ValueError("incomplete wheel pause history")
        for (sent, _), row in zip(actions, result):
            start = sent * 1000 - origin
            dom = start + max(0, row["dom_us"]) * 1000
            end = start + (row.get("marker_ack_us") or row["raf_us"]) * 1000
            if start < elapsed[0] or max(dom, end) > elapsed[-1]:
                raise ValueError("incomplete wheel coverage")
            row["pause_to_dom_ns"] = covered(pauses, start, dom)
            if row.get("marker_ack_us") is not None:
                row["pause_dom_to_marker_ns"] = covered(pauses, dom, end)
    return result


def profile_timeline(samples, last_write_ns=None):
    if len(samples) < 2 or len({s["pid"] for s in samples}) != 1:
        raise ValueError("use a fresh profile for a single Dev boot")
    elapsed = [s["elapsed_ns"] for s in samples]
    if any(a >= b for a, b in zip(elapsed, elapsed[1:])):
        raise ValueError("unordered samples or multiple boots")
    origins = {s.get("origin_unix_ns") for s in samples}
    if len(origins) != 1:
        raise ValueError("inconsistent profile origins")
    origin = origins.pop()
    pauses = []
    if origin is None:
        if last_write_ns is None:
            raise ValueError("frame alignment requires an explicit UTC origin")
        origin = last_write_ns - elapsed[-1]
    else:
        for s in samples:
            for offset, duration in s["pauses_ns"]:
                if offset < 0 or duration < 1_000_000:
                    raise ValueError("invalid pause span")
                pauses.append((offset, offset + duration))
    return origin, elapsed, pauses


def summarize(report, samples, last_write_ns, events=None, window_id=None):
    if not report["valid"] or len(report["passes"]) != 2:
        raise ValueError("expected a valid two-pass scroll report")
    clock = round(report["origin"] * 1_000_000)
    if samples is None:
        if not events:
            raise ValueError("expected a WHPX profile or WinUI frames")
        origin, pauses = clock, None
    else:
        origin, elapsed, pauses = profile_timeline(samples, last_write_ns if events is None else None)
        keys = [key for key in OPERATIONS if key in samples[0]["calls"]]
    page = clock - origin

    def window(first, last):
        a, b = samples[first]["calls"], samples[last]["calls"]
        delta = {key: {unit: b[key][unit] - a[key][unit] for unit in ("count", "ns")}
                 for key in keys}
        if any(n < 0 for counter in delta.values() for n in counter.values()):
            raise ValueError("counters reset within the capture")
        return {
            "samples": [first, last],
            "covered_ns": elapsed[last] - elapsed[first],
            "calls": delta,
        }

    results = []
    for phase in report["passes"]:
        start = page + round(phase["start"] * 1_000_000)
        end = start + round(phase["frames"][-1] * 1_000_000)
        frames = phase["frames"]
        _, left, right = max((b - a, a, b) for a, b in zip([0] + frames, frames))
        gap_start = start + round(left * 1_000_000)
        gap_end = start + round(right * 1_000_000)
        result = {"pass_ns": [start, end], "longest_gap_ns": [gap_start, gap_end]}
        results.append(result)
        if samples is None:
            continue
        indices = [i for i, t in enumerate(elapsed) if start <= t <= end]
        if len(indices) < 2 or start < elapsed[0] or end > elapsed[-1]:
            raise ValueError("incomplete pass coverage, check clocks and last write time")
        first, last = indices[0], indices[-1]
        before = max(i for i, t in enumerate(elapsed) if t <= gap_start)
        after = min(i for i, t in enumerate(elapsed) if t >= gap_end)
        result.update(window(first, last), enclosing_samples=window(before, after))
    key = "page_origin_unix_ns" if samples is None else "profile_origin_unix_ns"
    aligned = {key: origin, "passes": results}
    if report.get("live"):
        # DOM images can leave the viewport and be removed during scroll.
        # Use net growth only, never count this as decoder throughput.
        baseline, first = report["baseline"], report["first"]
        if not 0 < baseline["at_ms"] < first["at_ms"]:
            raise ValueError("out-of-order homepage snapshots")
        aligned["homepage"] = {
            "first_image_response_ms": baseline["first_response_ms"],
            "baseline_covers_per_second": 1000 * baseline["covers"] / baseline["at_ms"],
            "scroll_net_covers_per_second": (1000 * (first["covers"] - baseline["covers"])
                                              / (first["at_ms"] - baseline["at_ms"])),
        }
    if samples is not None and "origin_unix_ns" in samples[0]:
        aligned["pause_lost"] = sum(s["pause_lost"] for s in samples)
        for result in results:
            result["pause_union_ns"] = covered(pauses, *result["pass_ns"])
            result["pause_in_longest_gap_ns"] = covered(pauses, *result["longest_gap_ns"])
    # A valid slow run can still have outstanding requests. Keep the WHPX
    # timeline without biasing the latency summary toward completed images.
    image_waits = None
    if (report.get("requested") and len(report["requests"]) == report["requested"]
            and len(report["decoded"]) == report["requested"]):
        aligned["images"] = image_timings(report)
        responses = dict(report["requests"])
        # Promise completion can be delayed by the same stall. Count overlap,
        # never attribute this interval to image decoder CPU consumption.
        image_waits = [(page + round(responses[f"{i}.png"] * 1_000_000),
                        page + round(end * 1_000_000)) for i, end in report["decoded"]]
    if events is not None:
        frame_timeline(events, origin, results, window_id, report["passes"], pauses, image_waits)
    return aligned


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("scroll", type=Path)
    parser.add_argument("profile", type=Path, nargs="?", help="WHPX JSONL (optional with --frames)")
    parser.add_argument("--last-write-ns", type=int, help="original profile mtime if copied")
    parser.add_argument("--frames", type=Path, help="TRAMES_FRAME_PROFILE JSONL from the same boot")
    parser.add_argument("--window", type=int, help="numeric window id in the frame profile")
    args = parser.parse_args()
    report = json.loads(args.scroll.read_text())
    events = [json.loads(s) for s in args.frames.read_text().splitlines()] if args.frames else None
    samples = [json.loads(s) for s in args.profile.read_text().splitlines()] if args.profile else None
    if "actions_us" in report:
        if events is None:
            parser.error("wheel reports require --frames")
        data = wheel_timings(report, events, args.window, samples)
    else:
        if args.profile is None and events is None:
            parser.error("scroll reports require --frames or a WHPX profile")
        modified = args.last_write_ns or (args.profile.stat().st_mtime_ns if args.profile else None)
        data = summarize(report, samples, modified, events, args.window)
    print(json.dumps(data, indent=2))
