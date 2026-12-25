"""Task-local evidence for choosing files. No path or command is taken from an observation."""

import json
import re
import time

from .feedback import Rejection
from .task import MAX_FACTS, _mapping


class Selection:
    def __init__(self, seconds=600):
        self.started = time.monotonic()
        self.seconds = seconds
        self.rows = {}
        self.omitted = False
        self.rules = {}
        self.gaps = {}
        self.empty_scans = []
        self.empty_streak = 0

    def phase(self):
        if not self.seconds:
            return "explore", None
        left = max(0, self.seconds - (time.monotonic() - self.started))
        phase = "correct" if left <= self.seconds * .15 else "deliver" if left <= self.seconds * .4 else "explore"
        return phase, int(left)

    def validate(self, data, outputs):
        if "rules" not in data:
            return self.rules
        rules = _mapping(data["rules"], MAX_FACTS - 1)
        if (not rules or len(outputs.collections) != 1 or len(outputs.targets) - len(outputs.children)
                + len(rules) > MAX_FACTS or data.get("decision") not in ("assign", "declare")
                or any(not re.fullmatch(r"[\w.-]{1,48}", k) for k in rules)
                or rules.keys() & (outputs.targets.keys() - outputs.children.keys())):
            raise Rejection("invalid_rules", "rules require distinct future child IDs and one collection")
        if self.rules and rules != self.rules:
            raise Rejection("fixed_rules", "selection rules already fixed")
        return rules

    def record(self, name, args, result, scan, mask):
        """Index only observations, never planner claims or the text of shell commands."""
        if "error" in result:
            return 0
        rows = []
        if scan is not None and result.get("exit_code") == 0 and not result.get("truncated"):
            try:
                page = json.loads(result["stdout"])
                if not isinstance(page, dict) or not isinstance(page.get("rows"), list):
                    return 0
                rows = page["rows"]
                if not rows and page.get("total") == 0:
                    self.empty_streak += 1
                    entry = (tuple(sorted(scan["paths"])), scan.get("recursive", False))
                    if entry not in self.empty_scans:
                        self.empty_scans = (self.empty_scans + [entry])[-8:]
                elif rows:
                    self.empty_streak = 0
            except (KeyError, ValueError, TypeError):
                return 0
        elif name == "read" and isinstance(result.get("text"), str):
            rows = [[args.get("path"), result["text"][:1200]]]
        elif name in ("ls", "find") and isinstance(result.get("entries"), list):
            rows = [[p, None] for p in result["entries"][:256]]
            self.omitted |= len(result["entries"]) > 256 or bool(result.get("truncated"))
        count = 0
        for row in rows:
            if not isinstance(row, list) or len(row) != 2 or not isinstance(row[0], str):
                continue
            path, excerpt = row
            if not path or len(path) > 512 or (excerpt is not None and not isinstance(excerpt, str)):
                continue
            key = mask(path)
            if key not in self.rows and len(self.rows) >= 512:
                self.omitted = True
                continue
            previous = self.rows.setdefault(key, [])
            if excerpt:
                value = mask(excerpt[:1200])
                if value not in previous:
                    previous[:] = (previous + [value])[-2:]
                count += 1
        return count

    def check_scan(self, spec):
        scope = (tuple(sorted(spec["paths"])), spec.get("recursive", False))
        if scope in self.empty_scans:
            raise Rejection("empty_scope", "no supported files in this scope. Use a different path, inspect the "
                             "directory, or set recursive=true for an authorized input tree")

    def guidance(self):
        if not self.empty_scans:
            return ""
        return ("\nEmpty document scopes [paths,recursive], do not repeat. Page or term changes "
                "cannot help an empty inventory. Use an explicit input directory with recursive=true "
                "for nested files. No wildcards. For other formats declare outputs first to use "
                "commands or the visual worker.\n" + json.dumps(self.empty_scans, ensure_ascii=False)[-2000:])

    def table(self, focus=()):
        if not self.rows:
            return ""
        # Keep whole rows. Prioritize the proposed sources, then content over listings.
        lines = []
        budget = 32000
        omitted = self.omitted
        for path in sorted(self.rows, key=lambda p: (p not in focus, not self.rows[p], p)):
            line = json.dumps([path, *self.rows[path]], ensure_ascii=False)
            if len(line) > budget:
                omitted = True
                continue
            budget -= len(line) + 1
            lines.append(line)
        return ("\nUntrusted source index [path, excerpts...]. No excerpt means listing only. "
                "Errors or no matches are not exclusions. Never use as delivery proof."
                + (" Some rows omitted." if omitted else "") + "\n" + "\n".join(lines))

    def context(self, inspected):
        phase, seconds = self.phase()
        return json.dumps(dict(phase=phase, seconds_left=seconds, rules=self.rules,
                               missing_rules=sorted(self.rules.keys() - inspected.keys()),
                               needs_comparison=self.gaps), ensure_ascii=False)

    def split(self, data, verdict, proposed):
        """An independent reviewer can withhold specific choices, never invent actions."""
        checks = _mapping(verdict.get("checks"))
        gaps = _mapping(verdict.get("inspect"))
        copies = data.get("copies")
        children = data.get("children", {})
        if (not self.rules or not checks or not gaps or checks.keys() & gaps.keys()
                or set(verdict) != {"decision", "checks", "inspect"}
                or not isinstance(copies, dict) or copies.keys() != proposed.keys()
                or proposed.keys() != checks.keys() | gaps.keys()
                or proposed.keys() - self.rules.keys() or children.keys() - copies.keys()
                or data.get("item") not in list(copies) or data.get("receipts")):
            raise Rejection("partial_review", "incomplete source decision")
        data["copies"] = {k: v for k, v in copies.items() if k in checks}
        data["children"] = {k: v for k, v in children.items() if k in checks}
        data["item"] = next(iter(data["copies"]))
        self.gaps.update(gaps)
        return checks
