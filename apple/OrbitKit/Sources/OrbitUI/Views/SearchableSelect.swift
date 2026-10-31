import OrbitKit
import SwiftUI

/// A field that opens a searchable list. Single choice closes on pick; with `multiple`
/// rows toggle, chosen ones are listed first, and the list stays open. Return picks the
/// first match.
struct SearchableSelect<Item: Identifiable & Hashable>: View where Item.ID == String {
    let summary: String
    var placeholder = "Choose…"
    let items: [Item]
    let selection: [String]
    var multiple = false
    let title: (Item) -> String
    var detail: (Item) -> String = { _ in "" }
    var trailing: (Item) -> String = { _ in "" }
    let keywords: (Item) -> [String]
    let onPick: (Item) -> Void

    @State private var open = false
    @State private var query = ""
    @FocusState private var searchFocused: Bool

    var body: some View {
        Button { open = true } label: {
            HStack(spacing: 6) {
                Text(summary.isEmpty ? placeholder : summary)
                    .lineLimit(1)
                    .foregroundStyle(summary.isEmpty ? .tertiary : .primary)
                Spacer(minLength: 4)
                Image(systemName: "chevron.up.chevron.down").font(.system(size: 10, weight: .semibold)).foregroundStyle(.secondary)
            }
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .popover(isPresented: $open, arrowEdge: .bottom) { panel }
        .accessibilityLabel(summary.isEmpty ? placeholder : summary)
        .accessibilityHint("Opens a searchable list")
    }

    private var filtered: [Item] {
        let hits = items.filter { PaperlessOptions.matches(query, keywords($0)) }
        guard multiple, query.isEmpty else { return hits }
        // Chosen ones first, in the order they were chosen.
        let chosen = selection.compactMap { id in hits.first { $0.id == id } }
        return chosen + hits.filter { !selection.contains($0.id) }
    }

    private var panel: some View {
        VStack(spacing: 0) {
            HStack(spacing: 6) {
                Image(systemName: "magnifyingglass").foregroundStyle(.secondary)
                TextField("Search", text: $query)
                    .textFieldStyle(.plain)
                    .focused($searchFocused)
                    .autocorrectionDisabled()
                    .onSubmit { if let first = filtered.first { pick(first) } }
                if !query.isEmpty {
                    Button { query = "" } label: { Image(systemName: "xmark.circle.fill").foregroundStyle(.tertiary) }
                        .buttonStyle(.plain)
                        .accessibilityLabel("Clear search")
                }
            }
            .padding(10)
            Divider()
            let rows = filtered
            if rows.isEmpty {
                Text("No matches").foregroundStyle(.secondary).frame(maxWidth: .infinity, maxHeight: .infinity)
            } else {
                ScrollView {
                    LazyVStack(spacing: 1) {
                        ForEach(rows) { item in
                            SelectRow(title: title(item), detail: detail(item), trailing: trailing(item),
                                      chosen: selection.contains(item.id)) { pick(item) }
                        }
                    }
                    .padding(6)
                }
            }
            if multiple {
                Divider()
                HStack {
                    Text("\(selection.count) selected").font(.caption).foregroundStyle(.secondary)
                    Spacer()
                    Button("Done") { open = false }.keyboardShortcut(.defaultAction)
                }
                .padding(.horizontal, 10).padding(.vertical, 8)
            }
        }
        .frame(width: 340, height: 380)
        .onAppear { query = ""; searchFocused = true }
    }

    private func pick(_ item: Item) {
        onPick(item)
        if multiple { query = "" } else { open = false }
    }
}

private struct SelectRow: View {
    let title: String
    let detail: String
    let trailing: String
    let chosen: Bool
    let action: () -> Void
    @State private var hovering = false

    var body: some View {
        Button(action: action) {
            HStack(spacing: 8) {
                Image(systemName: "checkmark")
                    .font(.system(size: 11, weight: .bold))
                    .foregroundStyle(OrbitTheme.accent)
                    .opacity(chosen ? 1 : 0)
                    .frame(width: 14)
                VStack(alignment: .leading, spacing: 1) {
                    Text(title).lineLimit(1)
                    if !detail.isEmpty { Text(detail).font(.caption).foregroundStyle(.secondary).lineLimit(1) }
                }
                Spacer(minLength: 6)
                if !trailing.isEmpty { Text(trailing).font(.caption.monospacedDigit()).foregroundStyle(.secondary) }
            }
            .padding(.horizontal, 8).padding(.vertical, 5)
            .background(RoundedRectangle(cornerRadius: 6).fill(.white.opacity(hovering ? 0.07 : 0)))
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .onHover { hovering = $0 }
        .accessibilityAddTraits(chosen ? [.isSelected] : [])
    }
}
