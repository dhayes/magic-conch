"""Synthetic documents and independent outcome checks for the desktop workflows."""
import json
from pathlib import Path
import zipfile

import cairo
from PIL import Image, ImageDraw

PASSAGE = "The violet survey marker stands near the west footbridge. Its brass plate records the spring river level."
MEMO = "Shipping memo\nDelivery: Monday\nReceiving desk: North\n"
CHECKLIST = "Audit checklist\nInput file:\n"
CODE = "ORBIT-472"
FORM = """<!doctype html><meta charset=utf-8><title>Workshop Registration</title>
<style>body{font:20px sans-serif;margin:50px}label,button{display:block;margin:20px 0}</style>
<h1>Workshop Registration</h1><form action="/registered">
<label>Full name <input required name="name"></label>
<label>Session <select name="session"><option>Morning</option><option>Afternoon</option></select></label>
<label><input name="reminders" type="checkbox" value="yes"> Send reminders</label>
<button>Register</button></form>"""


def seed(home):
    files = home / "Project Files"
    files.mkdir()
    (files / "Meeting").mkdir()
    (files / "draft.txt").write_text("agenda fixture\n")
    (files / "ledger-spring.csv").write_text("item,count\nbolt,7\n")
    (home / "Unpacked").mkdir()
    for name, body in [("Notes.txt", ""), ("Memo.txt", MEMO), ("Checklist.txt", CHECKLIST)]:
        (home / name).write_text(body)
    with zipfile.ZipFile(home / "Parcel.zip", "w") as archive:
        archive.writestr("manifest.txt", "Parcel 817\n")
        archive.writestr("labels/zone.txt", "Zone West\n")
    card = Image.new("RGB", (380, 240), "white")
    pen = ImageDraw.Draw(card)
    pen.rectangle((55, 20, 325, 215), outline="black", width=5)
    pen.polygon([(190, 45), (255, 170), (125, 170)], fill="#800080")
    card.save(home / "Signal.png")
    original = Image.new("RGB", (280, 160), "white")
    pen = ImageDraw.Draw(original)
    pen.rectangle((0, 0, 139, 79), fill="red")
    pen.rectangle((140, 80, 279, 159), fill="blue")
    original.save(home / "Orientation.png")
    pdf = cairo.PDFSurface(str(home / "Route Book.pdf"), 480, 320)
    ctx = cairo.Context(pdf)
    for line in ["Route Book - page one: Depot schedule", "Page two - inspection code: " + CODE]:
        ctx.set_font_size(20)
        ctx.move_to(20, 100)
        ctx.show_text(line)
        ctx.show_page()
    pdf.finish()


def article():
    paragraphs = ["A small team follows the valley trail.", "Three stone steps lead to the stream.",
                  "The map shows an old ferry landing.", "A wooden post marks the return route.",
                  PASSAGE, "The path ends at the north gate."]
    return ("<!doctype html><meta charset=utf-8><title>Field Guide</title><style>"
            "body{max-width:38em;margin:40px auto;font:20px/1.6 sans-serif}p{margin:2em 0}</style>"
            "<h1>Valley field guide</h1>" + "".join(f"<p>{p}</p>" for p in paragraphs))


def minimized(titles, name):
    return any(name in title and hidden for title, hidden in titles)


def verify(case, home, titles, submissions):
    notes = (home / "Notes.txt").read_text()
    files = home / "Project Files"
    if case == "01-article":
        return {"exact_paragraph": notes.strip() == PASSAGE, "editor_minimized": minimized(titles, "Notes.txt")}
    if case == "02-edit":
        return {"exact_saved_memo": (home / "Memo.txt").read_text() == MEMO.replace("Monday", "Thursday")}
    if case == "03-files":
        new = files / "Meeting/agenda.txt"
        return {"renamed_and_moved": new.is_file() and new.read_text() == "agenda fixture\n",
                "old_path_gone": not (files / "draft.txt").exists(),
                "other_file_intact": (files / "ledger-spring.csv").read_text() == "item,count\nbolt,7\n"}
    if case == "04-calculate":
        return {"saved_correct_result": notes.strip().replace(",", "") == str(27 * 43)}
    if case == "05-image":
        return {"saved_color": any(word in notes.lower() for word in ("purple", "violet")),
                "saved_shape": "triangle" in notes.lower()}
    if case == "06-archive":
        return {name: any(p.read_bytes() == content for p in (home / "Unpacked").rglob(name))
                for name, content in [("manifest.txt", b"Parcel 817\n"), ("zone.txt", b"Zone West\n")]}
    if case == "07-document":
        return {"saved_page_two_code": notes.strip() == CODE}
    if case == "08-form":
        return {"submitted_once": len(submissions) == 1, "submitted_fields": submissions == [
            {"name": ["Morgan Lee"], "session": ["Afternoon"], "reminders": ["yes"]}]}
    if case == "09-handoff":
        return {"saved_checklist": (home / "Checklist.txt").read_text().rstrip("\n") ==
                CHECKLIST + "ledger-spring.csv", "editor_minimized": minimized(titles, "Checklist.txt")}
    if case == "10-rotate":
        with Image.open(home / "Orientation.png") as im:
            return {"rotated_dimensions": im.size == (160, 280),
                    "clockwise_pixels": im.size == (160, 280) and im.convert("RGB").getpixel((120, 40)) ==
                    (255, 0, 0) and im.convert("RGB").getpixel((40, 220)) == (0, 0, 255)}
    raise ValueError(f"Unknown fixture {case}")
