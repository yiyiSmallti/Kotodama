"""Bounded director diagnostics. Only static codes and remediation go to application logs."""

from __future__ import annotations

import json
import logging

log = logging.getLogger(__name__)


class Rejection(ValueError):
    """Keep private details (paths, excerpts, model reasons) out of the public diagnostic."""

    def __init__(self, code: str, hint: str, detail: str = ""):
        super().__init__(hint + (" " + detail if detail else ""))
        self.code = code
        self.hint = hint


class Outage(Rejection):
    """The model did not answer: a deadline or its transport. Says nothing about the decision itself."""


def problem(stage, error):
    if isinstance(error, Rejection):
        return error
    if isinstance(error, json.JSONDecodeError):
        return Rejection("malformed_json", "Supply complete JSON arguments.",
                         f"Invalid JSON at line {error.lineno}, column {error.colno}.")
    message = str(error)
    if " requires 1.." in message:
        return Rejection("text_length", "Shorten or supply the required text field.", message[:160])
    if message in ("cannot change top-level deliverables", "cannot replace a child", "duplicate child target",
                   "invalid collection", "children need distinct IDs and a top-level parent",
                   "invalid deliverable ID", "too many deliverables", "invalid child",
                   "declare the top-level outputs first", "unexpected delivery evidence",
                   "invalid observation map", "invalid delivery hierarchy", "invalid review decision",
                   "expected a plan object", "plan too large", "nested plan", "invalid live flag"):
        return Rejection(message.replace(" ", "_").replace("-", "_"), message + ". Use the current inventory and schema.")
    # Legacy validators only return ValueError. Do not send arbitrary exception text to the log.
    hint = {
        "decision": "Use a supported call with exactly the required arguments.",
        "selection": "Compare the unresolved inputs with the original criteria.",
        "contract": "Keep declared targets fixed. Choose an unfinished item or inspect its contents.",
        "review": "Reopen unverified outputs and check every declared requirement.",
        "worker": "Check the live screen and use a single authorized operation.",
        "workspace": "Inspect the latest tool result before retrying.",
    }[stage]
    return Rejection(stage + "_invalid", hint, str(error)[:320])


def record(stage, issue):
    log.info("director refusal stage=%s reason=%s action=%s", stage, issue.code, issue.hint)
    return f"[{stage}/{issue.code}] {issue}"


TIMEOUTS = ("command timed out", "command interrupted or timed out, inspect effects before retrying")
# Said by the client's user, the client's own limits or the gateway. Never to be tried another way.
REFUSALS = ("local approval declined or expired", "workspace request denied or busy", "blocked by gateway policy",
            "link outside workspace policy", "tool disabled")
# Something may have been changed.
UNCLEAR = (*TIMEOUTS, "write verification failed", "workspace task failed", "invalid result",
           "stdout still open", "stderr still open")


def refused(result):
    error = result.get("error")
    # Other clients word it differently. "Permission denied" is the file system's, and an ordinary failure.
    return error in REFUSALS or isinstance(error, str) and "declined" in error


def unclear(result):
    """Whether a failed write or command may have had effects. An error that is not text says nothing."""
    return "error" in result and (not isinstance(result["error"], str) or result["error"] in UNCLEAR)


def workspace_issue(result, documents=False):
    """Interpret status fields only. Never classify on model-controlled command output."""
    error = result.get("error")
    if error in TIMEOUTS:
        if documents:
            return Rejection("scan_timeout", "Narrow the document set or page range.")
        return Rejection("command_timeout", "Inspect effects before issuing a different command.")
    if "error" in result:
        if error == "write verification failed":
            return Rejection("write_mismatch", "Inspect actual content before editing again.")
        if refused(result):
            return Rejection("approval_denied", "Stop. Do not bypass the client decision.")
        if unclear(result):
            return Rejection("effects_unclear", "Inspect effects before issuing a different request.")
        return Rejection("client_error", "Correct the request or choose another approach. Do not change permissions.",
                         str(error)[:200])
    if result.get("truncated"):
        return Rejection("output_truncated", "Read a narrower range. Remaining calls discarded.")
    return Rejection("nonzero_exit", "Inspect the command error and verify partial effects.")
