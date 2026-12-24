// A real Qt Widgets fixture. Build against Qt6Widgets and run in an isolated desktop.
#include <QApplication>
#include <QComboBox>
#include <QJsonDocument>
#include <QJsonObject>
#include <QLineEdit>
#include <QMainWindow>
#include <QMenuBar>
#include <QSaveFile>
#include <QSpinBox>
#include <QTimer>
#include <QVBoxLayout>

int main(int argc, char **argv) {
    QApplication app(argc, argv);
    if (app.arguments().size() != 2) return 2;
    QMainWindow window;
    window.setWindowTitle("Parity Qt");
    window.resize(420, 220);
    auto *body = new QWidget;
    auto *layout = new QVBoxLayout(body);
    auto *combo = new QComboBox;
    combo->setAccessibleName("Parity Combo");
    combo->addItems({"Alpha", "Beta", "Gamma"});
    layout->addWidget(combo);
    auto *spin = new QSpinBox;
    spin->setAccessibleName("Parity Spin");
    spin->setRange(0, 10);
    layout->addWidget(spin);
    auto *entry = new QLineEdit;
    entry->setAccessibleName("Parity Entry");
    layout->addWidget(entry);
    window.setCentralWidget(body);
    int commands = 0;
    auto *menu = window.menuBar()->addMenu("&File");
    menu->addAction("Count", [&] { ++commands; });
    QTimer timer;
    QObject::connect(&timer, &QTimer::timeout, [&] {
        QSaveFile file(app.arguments().at(1));
        if (!file.open(QIODevice::WriteOnly)) return;
        file.write(QJsonDocument(QJsonObject{{"combo", combo->currentText()}, {"spin", spin->value()},
                                            {"entry", entry->text()}, {"menu", commands}}).toJson());
        file.commit();
    });
    timer.start(40);
    window.show();
    return app.exec();
}
