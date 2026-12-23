"""Look at, approve and delete what was learned::

    python -m kotodama_model.memory [--dir DIR] list|show ID|approve NAME|disable ID|forget ID

Notes are called n-0001 and so on; every other name is a skill. A skill is only used once a person approved it.
"""

from __future__ import annotations

import argparse
import os
import re
import sys
from pathlib import Path

from .notes import Note, NoteStore


def default_dir() -> Path:
    return Path(os.environ.get("KOTODAMA_MEMORY") or Path.home() / ".kotodama" / "memory")


def _say(text: str = "") -> None:
    """Print without control characters: a model wrote these texts, and a terminal would obey them."""
    print("".join(c if c == "\n" or c.isprintable() else "\N{REPLACEMENT CHARACTER}" for c in text))


def _count(n: int, thing: str) -> str:
    return f"{n} {thing}" + ("" if n == 1 else "s")


def _one_line(text: str) -> str:
    return " ".join(text.split())


def _in_words(do: dict) -> str:
    if do["type"] == "click":
        times = {2: "double ", 3: "triple "}.get(do.get("count"), "")
        return f"{times}{do.get('button', 'left')} click"
    if do["type"] == "type_text":
        return f"type {do['text']!r}"
    if do["type"] == "key":
        return f"press {do['combo']}"
    return f"scroll {do['direction']} by {do['amount']}"


def _show_note(note: Note) -> None:
    _say(f"{note.id}: {note.text}")
    _say(f"state: {'disabled' if note.disabled else 'in use'}")
    for goal in note.goal.split("\n"):
        _say(f"learned from: {goal}")
    _say(f"platform: {note.platform or 'any'}")
    _say(f"sessions: {', '.join(note.sessions) or 'unknown'}")
    _say(f"created: {note.created}")
    _say(f"used: {_count(note.used, 'time')}, followed by success: {note.helped}")


def _show_skill(root: Path, skill) -> None:
    anchors = root / "skills" / skill.name / "anchors"
    _say(f"{skill.name}: {_one_line(skill.says)}")
    _say(f"state: {skill.state}")
    _say(f"goal: {_one_line(skill.goal)}")
    _say(f"platform: {skill.platform}, screen {skill.frame_size[0]}x{skill.frame_size[1]}")
    _say(f"created: {skill.created}")
    _say(f"used: {_count(skill.used, 'time')}, failed in a row: {skill.failed_in_a_row}")
    for name, about in skill.params.items():
        _say(f"parameter {{{name}}}: {_one_line(about)}")
    for i, step in enumerate(skill.steps, 1):
        where = f", {step.offset[0]} px right and {step.offset[1]} px down in the picture" if step.offset else ""
        _say(f"{i}. {_in_words(step.do)}{where}")
        if step.anchor:
            _say(f"   picture: {anchors / step.anchor}")
        if step.expect:
            _say(f"   then wait up to {step.timeout_s:g} s for: {anchors / step.expect}")


def _list(notes: NoteStore, skills) -> None:
    found = False
    for skill in skills.all():
        found = True
        _say(f"{skill.name}  [{skill.state}]  {_count(len(skill.steps), 'step')}, used {_count(skill.used, 'time')}  "
             f"{_one_line(skill.says)}")
    for note in notes.all():
        found = True
        _say(f"{note.id}  [{'disabled' if note.disabled else 'in use'}]  used {_count(note.used, 'time')}, "
             f"helped {note.helped}  {note.text}")
    if not found:
        _say(f"nothing learned yet in {notes.root}")


def _note(notes: NoteStore, command: str, id: str) -> None:
    note = next((n for n in notes.all() if n.id == id), None)
    if note is None:
        raise LookupError(f"there is no note {id}")
    if command == "show":
        _show_note(note)
    elif command == "approve":
        raise LookupError(f"{id} is a note, and only skills are approved: notes are used right away")
    elif command == "disable":
        notes.disable(id)
        _say(f"disabled {id}: {note.text}")
    else:
        note = notes.forget(id)
        _say(f"deleted {id}: {note.text}")


def _skill(root: Path, skills, command: str, name: str) -> None:
    try:
        if command == "show":
            _show_skill(root, skills.get(name))
        elif command == "approve":
            skill = skills.approve(name)
            _say("approved, the model may now use this by itself:")
            _show_skill(root, skill)
        elif command == "disable":
            _say(f"disabled {name}: {_one_line(skills.disable(name).says)}")
        else:  # also for a damaged one, whose pictures are still there
            skills.forget(name)
            _say(f"deleted the skill {name} and its pictures")
    except KeyError:
        raise LookupError(f"there is no skill {name} that can be read") from None


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(prog="python -m kotodama_model.memory", description="What Kotodama has learned.")
    parser.add_argument("--dir", type=Path, default=None, help="default: $KOTODAMA_MEMORY or ~/.kotodama/memory")
    commands = parser.add_subparsers(dest="command", required=True)
    commands.add_parser("list", help="everything, one line each")
    for command, what, about in (
        ("show", "ID", "a note, or a skill with its steps and pictures"),
        ("approve", "NAME", "let the model use a skill; look at it with `show` first"),
        ("disable", "ID", "keep it but use it no more"),
        ("forget", "ID", "delete it, with its pictures, without asking"),
    ):
        commands.add_parser(command, help=about).add_argument("id", metavar=what)
    args = parser.parse_args(argv)

    try:
        from .skills import SkillStore  # here, so that --help works without Pillow and numpy
    except ImportError as e:
        print(f'{e.name} is missing: pip install "kotodama-model[memory]"', file=sys.stderr)
        return 1

    if hasattr(sys.stdout, "reconfigure"):  # a console that cannot show Chinese must not end the command
        sys.stdout.reconfigure(errors="replace")
    root = (args.dir or default_dir()).expanduser()
    notes, skills = NoteStore(root), SkillStore(root)
    try:
        if args.command == "list":
            _list(notes, skills)
        elif re.fullmatch(r"n-\d+", args.id):
            _note(notes, args.command, args.id)
        else:
            _skill(root, skills, args.command, args.id)
    except (LookupError, OSError) as e:
        text = e.args[0] if isinstance(e, LookupError) and e.args else e
        print("".join(c if c.isprintable() else "?" for c in str(text)), file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
