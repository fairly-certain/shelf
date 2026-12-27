import SwiftUI

@main
struct ShelfApp: App {
    @Environment(\.scenePhase) private var scenePhase
    @State private var viewModel: ShelfViewModel

    init() {
        #if DEBUG
        if CommandLine.arguments.contains("--demo-fixtures") {
            _viewModel = State(initialValue: ShelfViewModel(demoMode: true))
            return
        }
        #endif
        _viewModel = State(initialValue: ShelfViewModel())
    }

    var body: some Scene {
        WindowGroup {
            Group {
                if viewModel.isPaired {
                    MainShelfView(viewModel: viewModel)
                } else {
                    OnboardingView(viewModel: viewModel)
                }
            }
            .tint(ShelfPalette.primary)
            .background(ShelfPalette.background.ignoresSafeArea())
            .onOpenURL { url in
                Task {
                    await viewModel.handleIncomingURL(url)
                }
            }
            .onChange(of: scenePhase) { _, newPhase in
                viewModel.handleScenePhaseChange(newPhase)
            }
        }
    }
}
