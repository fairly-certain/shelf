import SwiftUI
import WidgetKit

@main
struct ShelfControlsBundle: WidgetBundle {
    var body: some Widget {
        ShelfSnapControl()
        ShelfPasteControl()
    }
}

struct ShelfSnapControl: ControlWidget {
    var body: some ControlWidgetConfiguration {
        StaticControlConfiguration(kind: "dev.fairlycertain.shelf.control.snap") {
            ControlWidgetButton(action: OpenShelfSnapIntent()) {
                Label("Snap to Shelf", systemImage: "camera")
            }
        }
        .displayName("Snap to Shelf")
        .description("Open Shelf directly to the camera to snap a photo.")
    }
}

struct ShelfPasteControl: ControlWidget {
    var body: some ControlWidgetConfiguration {
        StaticControlConfiguration(kind: "dev.fairlycertain.shelf.control.paste") {
            ControlWidgetButton(action: OpenShelfPasteIntent()) {
                Label("Send to Shelf", systemImage: "doc.on.clipboard")
            }
        }
        .displayName("Send to Shelf")
        .description("Open Shelf ready to send your clipboard.")
    }
}
