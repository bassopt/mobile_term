import SwiftUI

struct SettingsView: View {
    @EnvironmentObject private var store: SessionStore
    @AppStorage(terminalTextSizeKey) private var textSize = defaultTerminalTextSize
    @AppStorage("keepScreenAwake") private var keepScreenAwake = false
    @State private var customMirror = ""
    @State private var confirmReset = false

    var body: some View {
        NavigationStack {
            Form {
                Section("Alpine Linux") {
                    LabeledContent("Distribution", value: store.rootfs.osRelease)
                    LabeledContent("Architecture", value: store.rootfs.arch)
                    LabeledContent("Binaries", value: store.rootfs.hasNativeBinaries ? "Installed" : "Skeleton only")
                    LabeledContent("Disk usage", value: String(format: "%.1f MB", store.rootfs.diskMb))

                    TextField("Custom rootfs tarball URL (optional, https)", text: $customMirror)
                        .keyboardType(.URL)
                        .textInputAutocapitalization(.never)
                        .autocorrectionDisabled()

                    if store.downloading {
                        VStack(alignment: .leading, spacing: 6) {
                            ProgressView(value: store.downloadProgress)
                            Text(store.downloadStage ?? "Downloading…")
                                .font(.footnote)
                                .foregroundStyle(.secondary)
                        }
                    } else {
                        Button("Download plain Alpine (no extra tools)", systemImage: "arrow.down.circle") {
                            store.downloadRootfs(customURL: customMirror)
                        }
                    }

                    if let error = store.downloadError {
                        Text(error).foregroundStyle(.red).font(.footnote)
                    }

                    Button("Reset rootfs", role: .destructive) {
                        confirmReset = true
                    }
                    .disabled(store.downloading)
                    .confirmationDialog("Reset rootfs?", isPresented: $confirmReset, titleVisibility: .visible) {
                        Button("Delete everything", role: .destructive) { store.resetRootfs() }
                    } message: {
                        Text("This permanently deletes Alpine, installed packages and your files, including /root and /home.")
                    }
                }

                Section {
                    Picker(
                        "Default shell",
                        selection: Binding(
                            get: { store.rootfs.defaultShell },
                            set: { store.updateDefaultShell($0) }
                        )
                    ) {
                        ForEach(store.rootfs.availableShells, id: \.self) { shell in
                            Text(shell).tag(shell)
                        }
                    }
                    Stepper("Text size: \(Int(textSize)) pt", value: $textSize, in: 10...32)
                        .onChange(of: textSize) { _, newSize in
                            store.activeSession?.setFontSize(points: newSize)
                        }
                    Toggle("Keep screen awake while running", isOn: $keepScreenAwake)
                } header: {
                    Text("Terminal & Battery")
                } footer: {
                    Text("To save battery, screen wake-lock is off by default and automatically paused in Low Power Mode. Frame rate drops from 30 FPS to 15 FPS in Low Power Mode and rendering pauses in the background.")
                }
            }
            .navigationTitle("Settings")
            .onAppear { store.refreshRootfs() }
        }
    }
}
