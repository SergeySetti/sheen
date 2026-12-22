"""Writes the Excel fixtures (made-up data): python tests/gen/make_xlsx.py [OUT_DIR]

messy.xlsx   banner rows, dates, errors, mixed and unnamed columns, hidden and empty sheets
single.xlsx  one plain sheet
"""

import sys
from datetime import date, datetime, time, timedelta
from pathlib import Path

from openpyxl import Workbook
from openpyxl.chart import BarChart, Reference


def messy(path):
    wb = Workbook()
    ws = wb.active
    ws.title = "Клієнти 2024"
    ws["B1"] = "Звіт: клієнти"
    ws.merge_cells("B1:F1")
    ws["B2"] = "дата:"
    ws["C2"] = date(2024, 5, 1)
    head = ["№", "Ім'я", "Телефон", "Дата народження", "Сума,\nгрн", "Активний", "Код", "Час", None]
    rows = [
        [1, "Олена Ґудзь", 380000000001, date(1990, 1, 2), 10.5, True, "007", time(9, 30), None],
        [2, "Іван | Ткач", 380000000002, date(1985, 12, 31), 20, False, 42, time(18, 0), "примітка"],
        [3, "'Лапка\" <&>", None, None, "#N/A", None, None, None, None],
        [4, "два\nрядки", 380000000004, date(2001, 2, 28), -3, True, "x_y", time(0, 0, 5), None],
    ]
    for j, h in enumerate(head):
        ws.cell(4, 2 + j, h)
    r = 5
    for row in [*rows[:2], None, *rows[2:]]:
        for j, v in enumerate(row or []):
            ws.cell(r, 2 + j, v)
        r += 1
    ws.cell(20, 40).number_format = "0.00"  # formatted, but empty

    ws = wb.create_sheet("Events")
    ws.append([None, "when", "took", "share"])  # an unnamed index, as pandas writes it
    for i in range(3):
        ws.append([i, datetime(2024, 1, 1 + i, 12 * (i % 2)), timedelta(hours=30, minutes=i), 0.25 * i])
        ws.cell(ws.max_row, 3).number_format = "[h]:mm:ss"
    ws.append([None, "when", "took", "share"])  # the header once more
    ws.append([3, datetime(2024, 1, 4, 23, 59, 59), timedelta(seconds=1), 1])
    ws.cell(ws.max_row, 3).number_format = "[h]:mm:ss"

    ws = wb.create_sheet("secret")
    ws.sheet_state = "hidden"
    for i in range(3):
        ws.append([i, i * 1.5])
    wb.create_sheet("empty")
    chart = BarChart()
    chart.add_data(Reference(wb["secret"], min_col=1, min_row=1, max_row=3))
    wb.create_chartsheet("chart").add_chart(chart)
    wb.save(path)


def single(path):
    wb = Workbook()
    wb.active.append(["id", "name"])
    for i in range(1, 4):
        wb.active.append([i, f"name {i}"])
    wb.save(path)


if __name__ == "__main__":
    out = Path(sys.argv[1] if len(sys.argv) > 1 else "tests/fixtures/xlsx")
    messy(out / "messy.xlsx")
    single(out / "single.xlsx")
