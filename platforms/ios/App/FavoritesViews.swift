import MotoNavigationCore
import SwiftUI

enum FavoriteIconHelper {
    struct Preset: Identifiable {
        let icon: String
        let label: String
        var id: String { icon }
    }

    static let presets: [Preset] = [
        Preset(icon: "home", label: "Casa"),
        Preset(icon: "work", label: "Trabajo"),
        Preset(icon: "wrench", label: "Taller"),
        Preset(icon: "heart", label: "Favorito"),
        Preset(icon: "star", label: "Otro"),
    ]

    static func systemImage(for icon: String) -> String {
        switch icon {
        case "home": return "house.fill"
        case "work": return "briefcase.fill"
        case "wrench": return "wrench.and.screwdriver.fill"
        case "heart": return "heart.fill"
        case "pin": return "mappin.circle.fill"
        default: return "star.fill"
        }
    }

    static func tintColor(for icon: String) -> Color {
        switch icon {
        case "home": return .blue
        case "work": return .green
        case "wrench": return .orange
        case "heart": return .red
        default: return .yellow
        }
    }
}

struct SaveFavoriteSheet: View {
    @ObservedObject var model: AppModel
    let place: PlaceSearchResult?
    let existing: FavoriteAddress?

    @Environment(\.dismiss) private var dismiss

    var body: some View {
        NavigationStack {
            SaveFavoriteForm(
                model: model,
                place: place,
                existing: existing,
                showCancelButton: true,
                onComplete: { dismiss() }
            )
        }
    }
}

private struct SaveFavoriteForm: View {
    @ObservedObject var model: AppModel
    let place: PlaceSearchResult?
    let existing: FavoriteAddress?
    let showCancelButton: Bool
    let onComplete: () -> Void

    @State private var label: String
    @State private var icon: String
    @State private var isSaving = false
    @State private var errorMessage: String?

    init(
        model: AppModel,
        place: PlaceSearchResult?,
        existing: FavoriteAddress?,
        showCancelButton: Bool,
        onComplete: @escaping () -> Void
    ) {
        self.model = model
        self.place = place
        self.existing = existing
        self.showCancelButton = showCancelButton
        self.onComplete = onComplete
        _label = State(initialValue: existing?.label ?? place?.name ?? "")
        _icon = State(initialValue: existing?.icon ?? "star")
    }

    private var placeSummary: String {
        existing?.placeName ?? place?.name ?? ""
    }

    var body: some View {
        Form {
            if !placeSummary.isEmpty {
                Section("Ubicación") {
                    Text(placeSummary)
                        .font(.subheadline)
                        .foregroundStyle(.secondary)
                }
            }
            Section("Tipo") {
                ScrollView(.horizontal, showsIndicators: false) {
                    HStack(spacing: 10) {
                        ForEach(FavoriteIconHelper.presets) { preset in
                            Button {
                                selectPreset(preset)
                            } label: {
                                Label(preset.label, systemImage: FavoriteIconHelper.systemImage(for: preset.icon))
                                    .font(.subheadline.weight(.medium))
                                    .padding(.horizontal, 12)
                                    .padding(.vertical, 8)
                                    .background(
                                        icon == preset.icon
                                            ? Color.blue.opacity(0.18)
                                            : Color(uiColor: .secondarySystemGroupedBackground),
                                        in: Capsule()
                                    )
                                    .overlay(
                                        Capsule().stroke(
                                            icon == preset.icon ? Color.blue : Color.clear,
                                            lineWidth: 1.2
                                        )
                                    )
                            }
                            .buttonStyle(.plain)
                        }
                    }
                    .padding(.vertical, 4)
                }
                .listRowInsets(EdgeInsets(top: 6, leading: 12, bottom: 6, trailing: 12))
            }
            Section("Nombre en tus favoritas") {
                TextField("Ej. Casa, Trabajo, Taller", text: $label)
                    .disabled(isSaving)
                    .accessibilityIdentifier("favorite-label-field")
            }
            if let errorMessage {
                Section {
                    Text(errorMessage).foregroundStyle(.red)
                }
            }
            if let existing {
                Section {
                    Button(role: .destructive) {
                        deleteFavorite(existing.id)
                    } label: {
                        Text("Eliminar de favoritas")
                    }
                    .disabled(isSaving)
                }
            }
        }
        .navigationTitle(existing == nil ? "Guardar Favorita" : "Editar Favorita")
        .navigationBarTitleDisplayMode(.inline)
        .toolbar {
            if showCancelButton {
                ToolbarItem(placement: .cancellationAction) {
                    Button("Cancelar") { onComplete() }.disabled(isSaving)
                }
            }
            ToolbarItem(placement: .confirmationAction) {
                Button(isSaving ? "Guardando…" : "Guardar") {
                    save()
                }
                .disabled(isSaving || label.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
                .accessibilityIdentifier("favorite-save-button")
            }
        }
        .interactiveDismissDisabled(isSaving)
    }

    private func selectPreset(_ preset: FavoriteIconHelper.Preset) {
        icon = preset.icon
        let trimmed = label.trimmingCharacters(in: .whitespacesAndNewlines)
        if preset.icon != "star",
           trimmed.isEmpty || trimmed == placeSummary || FavoriteIconHelper.presets.contains(where: { $0.label == trimmed })
        {
            label = preset.label
        }
    }

    private func save() {
        isSaving = true
        errorMessage = nil
        Task {
            do {
                if let existing {
                    try await model.updateFavorite(id: existing.id, label: label, icon: icon)
                } else if let place {
                    try await model.saveFavorite(place: place, label: label, icon: icon)
                }
                onComplete()
            } catch {
                errorMessage = error.localizedDescription
                isSaving = false
            }
        }
    }

    private func deleteFavorite(_ id: String) {
        isSaving = true
        errorMessage = nil
        Task {
            do {
                try await model.deleteFavorite(id: id)
                onComplete()
            } catch {
                errorMessage = error.localizedDescription
                isSaving = false
            }
        }
    }
}

struct AddFavoritePickerSheet: View {
    @ObservedObject var model: AppModel

    @Environment(\.dismiss) private var dismiss
    @State private var query = ""
    @State private var isSearching = false
    @State private var results: [PlaceSearchResult] = []
    @State private var searchError: String?
    @State private var searchTask: Task<Void, Never>?

    private var shownPlaces: [PlaceSearchResult] {
        query.trimmingCharacters(in: .whitespacesAndNewlines).count >= 2 ? results : model.recentPlaces
    }

    var body: some View {
        NavigationStack {
            List {
                Section {
                    HStack(spacing: 10) {
                        Image(systemName: "magnifyingglass").foregroundStyle(.secondary)
                        TextField("Buscar lugar o dirección", text: $query)
                            .textInputAutocapitalization(.never)
                            .autocorrectionDisabled()
                        if !query.isEmpty {
                            Button {
                                query = ""
                                results = []
                                searchError = nil
                            } label: {
                                Image(systemName: "xmark.circle.fill").foregroundStyle(.secondary)
                            }
                            .buttonStyle(.borderless)
                        }
                    }
                }

                if isSearching {
                    Section {
                        HStack(spacing: 12) {
                            ProgressView()
                            Text("Buscando…").foregroundStyle(.secondary)
                        }
                    }
                } else if let searchError {
                    Section {
                        Text(searchError).foregroundStyle(.secondary)
                    }
                } else if !shownPlaces.isEmpty {
                    Section(query.trimmingCharacters(in: .whitespacesAndNewlines).count >= 2 ? "Resultados" : "Recientes") {
                        ForEach(Array(shownPlaces.enumerated()), id: \.offset) { _, place in
                            NavigationLink {
                                SaveFavoriteForm(
                                    model: model,
                                    place: place,
                                    existing: model.favoriteMatching(place),
                                    showCancelButton: false,
                                    onComplete: { dismiss() }
                                )
                            } label: {
                                VStack(alignment: .leading, spacing: 4) {
                                    Text(place.name).foregroundStyle(.primary)
                                    let area = place.displayArea.isEmpty
                                        ? [place.city, place.district].filter { !$0.isEmpty }.joined(separator: " · ")
                                        : place.displayArea
                                    let detail = [area, place.address].filter { !$0.isEmpty }.joined(separator: " · ")
                                    if !detail.isEmpty {
                                        Text(detail).font(.subheadline).foregroundStyle(.secondary).lineLimit(2)
                                    }
                                }
                                .padding(.vertical, 4)
                            }
                        }
                    }
                } else {
                    Section {
                        Text("Escribe al menos 2 caracteres para buscar una dirección.")
                            .foregroundStyle(.secondary)
                    }
                }
            }
            .listStyle(.insetGrouped)
            .navigationTitle("Agregar Favorita")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button("Cerrar") { dismiss() }
                }
            }
            .onChange(of: query) { _, newValue in
                scheduleSearch(newValue)
            }
            .onDisappear { searchTask?.cancel() }
        }
    }

    private func scheduleSearch(_ raw: String) {
        searchTask?.cancel()
        searchError = nil
        let trimmed = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        guard trimmed.count >= 2 else {
            results = []
            isSearching = false
            return
        }
        isSearching = true
        searchTask = Task {
            do {
                try await Task.sleep(for: .milliseconds(400))
                let found = try await model.searchPlacesForFavorites(keywords: trimmed)
                guard !Task.isCancelled else { return }
                results = found
                isSearching = false
                if found.isEmpty {
                    searchError = "No se encontraron lugares."
                }
            } catch is CancellationError {
                return
            } catch {
                guard !Task.isCancelled else { return }
                results = []
                isSearching = false
                searchError = "Error al buscar direcciones."
            }
        }
    }
}
