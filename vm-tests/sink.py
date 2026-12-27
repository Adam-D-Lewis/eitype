import sys
from PyQt6.QtWidgets import QApplication, QPlainTextEdit
app = QApplication(sys.argv)
app.setDesktopFileName("sink")
w = QPlainTextEdit(); w.setWindowTitle("SINK"); w.resize(700, 400)
def save():
    with open("/tmp/sink.txt", "w", encoding="utf-8") as f: f.write(w.toPlainText())
w.textChanged.connect(save); save(); w.show(); w.setFocus()
app.exec()
