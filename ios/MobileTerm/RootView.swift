import SwiftUI

extension Color {
    /// Matches GuacaRust's OLED sidebar palette.
    static let sidebar = Color(red: 0.055, green: 0.067, blue: 0.09)
    static let sidebarRow = Color(red: 0.095, green: 0.11, blue: 0.14)
}

struct RootView: View {
    @EnvironmentObject private var store: SessionStore
    @State private var showSettings = false
    @State private var column = NavigationSplitViewColumn.detail
    @State private var visibility = NavigationSplitViewVisibility.detailOnly

    var body: some View {
        NavigationSplitView(columnVisibility: $visibility, preferredCompactColumn: $column) {
            SessionsSidebarView(
                onSelect: {
                    showSettings = false
                    column = .detail
                }
            )
            .safeAreaInset(edge: .bottom, spacing: 0) {
                Button {
                    showSettings = true
                    column = .detail
                } label: {
                    Label("Settings", systemImage: "gearshape")
                        .foregroundStyle(Color.white)
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .padding(14)
                        .background(showSettings ? Color.accentColor.opacity(0.18) : .clear, in: .rect(cornerRadius: 10))
                        .contentShape(.rect)
                }
                .buttonStyle(.plain)
                .padding(8)
                .background(Color.sidebar)
            }
            .navigationSplitViewColumnWidth(min: 260, ideal: 300, max: 380)
        } detail: {
            if showSettings {
                SettingsView()
            } else if let session = store.activeSession {
                SessionView(
                    controller: session,
                    onClose: { store.closeSession(session.id) },
                    onSidebar: {
                        visibility = visibility == .detailOnly ? .all : .detailOnly
                        column = column == .detail ? .sidebar : .detail
                    }
                )
                .id(session.id)
                .toolbar(.hidden, for: .navigationBar)
            } else {
                ContentUnavailableView {
                    Label("No shell open", systemImage: "terminal")
                } description: {
                    Text("Start a new Debian Trixie slim shell.")
                } actions: {
                    Button("New Shell") {
                        store.newSession()
                        column = .detail
                    }
                    .buttonStyle(.borderedProminent)
                }
            }
        }
        .onChange(of: store.activeID) { _, id in
            if id == nil, !showSettings { column = .sidebar }
        }
    }
}

private struct SessionsSidebarView: View {
    @EnvironmentObject private var store: SessionStore
    let onSelect: () -> Void

    var body: some View {
        List {
            Section("Debian Trixie Slim") {
                ForEach(store.sessions) { session in
                    HStack {
                        Button {
                            store.activeID = session.id
                            onSelect()
                        } label: {
                            HStack(spacing: 12) {
                                Image(systemName: "terminal.fill")
                                    .foregroundStyle(Color(red: 0.29, green: 0.87, blue: 0.50))
                                VStack(alignment: .leading, spacing: 2) {
                                    Text(session.title).foregroundStyle(.white)
                                    Text(store.rootfs.osRelease)
                                        .font(.caption)
                                        .foregroundStyle(.secondary)
                                }
                                Spacer()
                            }
                            .contentShape(.rect)
                        }
                        .buttonStyle(.borderless)
                        Button("Close", systemImage: "xmark.circle") {
                            store.closeSession(session.id)
                        }
                        .labelStyle(.iconOnly)
                        .tint(.secondary)
                        .buttonStyle(.borderless)
                    }
                    .listRowBackground(
                        store.activeID == session.id ? Color.accentColor.opacity(0.22) : Color.sidebarRow
                    )
                }
            }
        }
        .scrollContentBackground(.hidden)
        .background(Color.sidebar)
        .navigationTitle("Shells")
        .toolbar {
            Button("New shell", systemImage: "plus") {
                store.newSession()
                onSelect()
            }
        }
    }
}
