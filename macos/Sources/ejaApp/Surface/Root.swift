import ejaClient
import SwiftUI

struct ejaSurface: View {
    @ObservedObject var client: HostClient
    @ObservedObject var shell: ShellState
    @ObservedObject var updater: AppUpdater
    @StateObject private var ui = ContentUIState()

    var body: some View {
        ContentView(client: client, shell: shell, ui: ui, updater: updater)
    }
}
