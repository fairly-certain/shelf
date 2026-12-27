import UIKit

/// Pure-UIKit Shelf Keyboard Extension (`< 25 MB` RSS budget).
///
/// Reads recent non-sensitive text/code/link/colour clips from the App Group cache,
/// refreshes on demand when `hasFullAccess` is enabled, and inserts text directly via
/// `textDocumentProxy.insertText(_:)` with zero iOS paste permission banners.
/// Never logs or stores anything typed by the user.
final class ShelfKeyboardViewController: UIInputViewController, UITableViewDataSource, UITableViewDelegate {
    private static let cellReuseID = "ShelfKeyboardClipCell"
    private static let keyboardHeight: CGFloat = 230

    private let configStore = ShelfConfigStore()
    private let tokenStore = KeychainStore()
    private let cache = RecentClipsCache()
    private let client = ExtensionInboxClient()

    private var config: ShelfConfig?
    private var token: String?
    private var clips: [RecentClipSummary] = []
    private var loadingClipId: String?
    private var activeInsertTask: Task<Void, Never>?
    private var insertGeneration: UInt64 = 0
    private var isRefreshing = false

    private let topBar = UIView()
    private let titleLabel = UILabel()
    private let statusLabel = UILabel()
    private let switchButton = UIButton(type: .system)
    private let refreshButton = UIButton(type: .system)
    private let backspaceButton = UIButton(type: .system)
    private let tableView = UITableView(frame: .zero, style: .plain)
    private let emptyLabel = UILabel()
    private let separatorLine = UIView()

    private var heightConstraint: NSLayoutConstraint?

    override func viewDidLoad() {
        super.viewDidLoad()
        setupViews()
        registerForTraitChanges([UITraitUserInterfaceStyle.self]) { (vc: ShelfKeyboardViewController, _) in
            vc.applyPalette()
        }
        applyPalette()
        reloadState()
    }

    override func viewWillAppear(_ animated: Bool) {
        super.viewWillAppear(animated)
        reloadState()
    }

    override func viewWillDisappear(_ animated: Bool) {
        super.viewWillDisappear(animated)
        cancelPendingInsert()
    }

    override func textWillChange(_ textInput: UITextInput?) {
        super.textWillChange(textInput)
        cancelPendingInsert()
    }

    override func textDidChange(_ textInput: UITextInput?) {
        super.textDidChange(textInput)
        cancelPendingInsert()
    }

    override func selectionWillChange(_ textInput: UITextInput?) {
        super.selectionWillChange(textInput)
        cancelPendingInsert()
    }

    override func selectionDidChange(_ textInput: UITextInput?) {
        super.selectionDidChange(textInput)
        cancelPendingInsert()
    }

    private func cancelPendingInsert() {
        insertGeneration &+= 1
        activeInsertTask?.cancel()
        activeInsertTask = nil
        if let prevId = loadingClipId {
            loadingClipId = nil
            if let idx = clips.firstIndex(where: { $0.id == prevId }) {
                tableView.reloadRows(at: [IndexPath(row: idx, section: 0)], with: .none)
            } else {
                tableView.reloadData()
            }
        }
    }

    private func setupViews() {
        let h = view.heightAnchor.constraint(equalToConstant: Self.keyboardHeight)
        h.priority = .defaultHigh
        h.isActive = true
        heightConstraint = h

        topBar.translatesAutoresizingMaskIntoConstraints = false
        view.addSubview(topBar)

        separatorLine.translatesAutoresizingMaskIntoConstraints = false
        view.addSubview(separatorLine)

        switchButton.translatesAutoresizingMaskIntoConstraints = false
        switchButton.setImage(UIImage(systemName: "globe"), for: .normal)
        switchButton.accessibilityLabel = "Next keyboard"
        if needsInputModeSwitchKey {
            switchButton.addTarget(self, action: #selector(handleInputModeList(from:with:)), for: .allTouchEvents)
        } else {
            switchButton.addTarget(self, action: #selector(handleSwitchKeyboard), for: .touchUpInside)
        }

        titleLabel.translatesAutoresizingMaskIntoConstraints = false
        titleLabel.text = "Shelf"
        titleLabel.font = .systemFont(ofSize: 15, weight: .semibold)

        statusLabel.translatesAutoresizingMaskIntoConstraints = false
        statusLabel.font = .systemFont(ofSize: 12, weight: .regular)
        statusLabel.lineBreakMode = .byTruncatingTail

        refreshButton.translatesAutoresizingMaskIntoConstraints = false
        refreshButton.setImage(UIImage(systemName: "arrow.clockwise"), for: .normal)
        refreshButton.accessibilityLabel = "Refresh clips"
        refreshButton.addTarget(self, action: #selector(handleRefresh), for: .touchUpInside)

        backspaceButton.translatesAutoresizingMaskIntoConstraints = false
        backspaceButton.setImage(UIImage(systemName: "delete.left"), for: .normal)
        backspaceButton.accessibilityLabel = "Delete"
        backspaceButton.addTarget(self, action: #selector(handleBackspace), for: .touchUpInside)

        let leftStack = UIStackView(arrangedSubviews: [switchButton, titleLabel, statusLabel])
        leftStack.translatesAutoresizingMaskIntoConstraints = false
        leftStack.axis = .horizontal
        leftStack.alignment = .center
        leftStack.spacing = 8

        let rightStack = UIStackView(arrangedSubviews: [refreshButton, backspaceButton])
        rightStack.translatesAutoresizingMaskIntoConstraints = false
        rightStack.axis = .horizontal
        rightStack.alignment = .center
        rightStack.spacing = 4

        topBar.addSubview(leftStack)
        topBar.addSubview(rightStack)

        tableView.translatesAutoresizingMaskIntoConstraints = false
        tableView.dataSource = self
        tableView.delegate = self
        tableView.register(ClipRowCell.self, forCellReuseIdentifier: Self.cellReuseID)
        tableView.rowHeight = UITableView.automaticDimension
        tableView.estimatedRowHeight = 48
        tableView.separatorInset = UIEdgeInsets(top: 0, left: 42, bottom: 0, right: 12)
        view.addSubview(tableView)

        emptyLabel.translatesAutoresizingMaskIntoConstraints = false
        emptyLabel.font = .systemFont(ofSize: 14, weight: .regular)
        emptyLabel.textAlignment = .center
        emptyLabel.numberOfLines = 0
        view.addSubview(emptyLabel)

        NSLayoutConstraint.activate([
            topBar.topAnchor.constraint(equalTo: view.topAnchor),
            topBar.leadingAnchor.constraint(equalTo: view.leadingAnchor),
            topBar.trailingAnchor.constraint(equalTo: view.trailingAnchor),
            topBar.heightAnchor.constraint(equalToConstant: 44),

            leftStack.leadingAnchor.constraint(equalTo: topBar.leadingAnchor, constant: 8),
            leftStack.centerYAnchor.constraint(equalTo: topBar.centerYAnchor),
            leftStack.trailingAnchor.constraint(lessThanOrEqualTo: rightStack.leadingAnchor, constant: -8),

            rightStack.trailingAnchor.constraint(equalTo: topBar.trailingAnchor, constant: -8),
            rightStack.centerYAnchor.constraint(equalTo: topBar.centerYAnchor),

            switchButton.widthAnchor.constraint(greaterThanOrEqualToConstant: 40),
            switchButton.heightAnchor.constraint(greaterThanOrEqualToConstant: 40),
            refreshButton.widthAnchor.constraint(greaterThanOrEqualToConstant: 40),
            refreshButton.heightAnchor.constraint(greaterThanOrEqualToConstant: 40),
            backspaceButton.widthAnchor.constraint(greaterThanOrEqualToConstant: 40),
            backspaceButton.heightAnchor.constraint(greaterThanOrEqualToConstant: 40),

            separatorLine.topAnchor.constraint(equalTo: topBar.bottomAnchor),
            separatorLine.leadingAnchor.constraint(equalTo: view.leadingAnchor),
            separatorLine.trailingAnchor.constraint(equalTo: view.trailingAnchor),
            separatorLine.heightAnchor.constraint(equalToConstant: 0.5),

            tableView.topAnchor.constraint(equalTo: separatorLine.bottomAnchor),
            tableView.leadingAnchor.constraint(equalTo: view.leadingAnchor),
            tableView.trailingAnchor.constraint(equalTo: view.trailingAnchor),
            tableView.bottomAnchor.constraint(equalTo: view.bottomAnchor),

            emptyLabel.centerXAnchor.constraint(equalTo: tableView.centerXAnchor),
            emptyLabel.centerYAnchor.constraint(equalTo: tableView.centerYAnchor),
            emptyLabel.leadingAnchor.constraint(greaterThanOrEqualTo: view.leadingAnchor, constant: 24),
            emptyLabel.trailingAnchor.constraint(lessThanOrEqualTo: view.trailingAnchor, constant: -24),
        ])
    }

    private func reloadState() {
        config = configStore.load()
        token = try? tokenStore.loadToken()

        guard let config else {
            clips = []
            refreshButton.isEnabled = false
            statusLabel.text = nil
            emptyLabel.text = "Open Shelf to pair this device."
            emptyLabel.isHidden = false
            tableView.isHidden = true
            tableView.reloadData()
            return
        }

        let cached = cache.load(forBaseUrl: config.baseUrl)
        clips = Self.filterInsertable(cached)
        refreshButton.isEnabled = hasFullAccess && token != nil && !isRefreshing

        if !hasFullAccess {
            statusLabel.text = "Offline cache"
        } else if token == nil {
            statusLabel.text = "Pair in Shelf"
        } else {
            statusLabel.text = nil
        }

        updateEmptyState()
        tableView.reloadData()
    }

    private func updateEmptyState() {
        if clips.isEmpty {
            emptyLabel.text = hasFullAccess
                ? "No recent text clips. Tap refresh."
                : "No cached text clips yet."
            emptyLabel.isHidden = false
            tableView.isHidden = true
        } else {
            emptyLabel.isHidden = true
            tableView.isHidden = false
        }
    }

    private func applyPalette() {
        let isDark = traitCollection.userInterfaceStyle == .dark
        let tokens = isDark ? ShelfPalette.dark : ShelfPalette.light

        view.backgroundColor = Self.uiColor(tokens.background)
        topBar.backgroundColor = Self.uiColor(tokens.surfaceContainerLow)
        separatorLine.backgroundColor = Self.uiColor(tokens.outlineVariant)
        titleLabel.textColor = Self.uiColor(tokens.onSurface)
        statusLabel.textColor = Self.uiColor(tokens.onSurfaceVariant)
        switchButton.tintColor = Self.uiColor(tokens.onSurface)
        refreshButton.tintColor = Self.uiColor(tokens.primary)
        backspaceButton.tintColor = Self.uiColor(tokens.onSurface)
        tableView.backgroundColor = Self.uiColor(tokens.background)
        tableView.separatorColor = Self.uiColor(tokens.outlineVariant)
        emptyLabel.textColor = Self.uiColor(tokens.onSurfaceVariant)
        tableView.reloadData()
    }

    private static func filterInsertable(_ entries: [RecentClipSummary]) -> [RecentClipSummary] {
        entries.filter { entry in
            let kind = entry.kind.lowercased()
            return kind != "image" && kind != "file"
        }
    }

    private static func uiColor(_ argb: UInt32) -> UIColor {
        let a = CGFloat((argb >> 24) & 0xFF) / 255.0
        let r = CGFloat((argb >> 16) & 0xFF) / 255.0
        let g = CGFloat((argb >> 8) & 0xFF) / 255.0
        let b = CGFloat(argb & 0xFF) / 255.0
        return UIColor(red: r, green: g, blue: b, alpha: a)
    }

    // MARK: - Actions

    @objc private func handleSwitchKeyboard() {
        advanceToNextInputMode()
    }

    @objc private func handleBackspace() {
        cancelPendingInsert()
        textDocumentProxy.deleteBackward()
    }

    @objc private func handleRefresh() {
        cancelPendingInsert()
        guard hasFullAccess, !isRefreshing, let config, let token else { return }
        isRefreshing = true
        refreshButton.isEnabled = false
        statusLabel.text = "Refreshing…"

        Task { @MainActor [weak self] in
            guard let self else { return }
            defer {
                self.isRefreshing = false
                self.refreshButton.isEnabled = self.hasFullAccess && self.token != nil
            }
            do {
                let fetched = try await self.client.fetchRecentClips(
                    config: config,
                    token: token,
                    limit: RecentClipsCache.maxEntries
                )
                self.cache.save(fetched, forBaseUrl: config.baseUrl)
                self.clips = Self.filterInsertable(fetched)
                self.statusLabel.text = nil
                self.updateEmptyState()
                self.tableView.reloadData()
            } catch {
                let host = ExtensionInboxClient.friendlyHostName(baseUrl: config.baseUrl)
                self.statusLabel.text = "Couldn't refresh"
                self.statusLabel.accessibilityLabel = ExtensionInboxClient.friendlyErrorMessage(error, hostLabel: host)
            }
        }
    }

    // MARK: - UITableViewDataSource & UITableViewDelegate

    func tableView(_ tableView: UITableView, numberOfRowsInSection section: Int) -> Int {
        clips.count
    }

    func tableView(_ tableView: UITableView, cellForRowAt indexPath: IndexPath) -> UITableViewCell {
        guard let cell = tableView.dequeueReusableCell(withIdentifier: Self.cellReuseID, for: indexPath) as? ClipRowCell else {
            return UITableViewCell()
        }
        let clip = clips[indexPath.row]
        let isDark = traitCollection.userInterfaceStyle == .dark
        let tokens = isDark ? ShelfPalette.dark : ShelfPalette.light
        cell.configure(
            clip: clip,
            isLoading: loadingClipId == clip.id,
            requiresOpenShelf: !hasFullAccess && !clip.hasVerifiedExactText,
            tokens: tokens
        )
        return cell
    }

    func tableView(_ tableView: UITableView, didSelectRowAt indexPath: IndexPath) {
        tableView.deselectRow(at: indexPath, animated: true)
        cancelPendingInsert()
        guard indexPath.row < clips.count else { return }
        let clip = clips[indexPath.row]

        if let exactText = clip.exactText {
            textDocumentProxy.insertText(exactText)
            statusLabel.text = nil
            return
        }

        guard hasFullAccess, let config, let token else {
            statusLabel.text = "Open Shelf for full clip"
            return
        }

        let gen = insertGeneration
        let targetDocId = textDocumentProxy.documentIdentifier
        loadingClipId = clip.id
        tableView.reloadRows(at: [indexPath], with: .none)

        activeInsertTask = Task { @MainActor [weak self] in
            guard let self else { return }
            defer {
                if gen == self.insertGeneration {
                    self.activeInsertTask = nil
                    self.loadingClipId = nil
                    if let idx = self.clips.firstIndex(where: { $0.id == clip.id }) {
                        self.tableView.reloadRows(at: [IndexPath(row: idx, section: 0)], with: .none)
                    } else {
                        self.tableView.reloadData()
                    }
                }
            }
            do {
                let fullText = try await self.client.fetchCompleteText(
                    config: config,
                    token: token,
                    itemId: clip.id
                )
                guard !Task.isCancelled,
                      gen == self.insertGeneration,
                      self.hasFullAccess,
                      self.textDocumentProxy.documentIdentifier == targetDocId
                else {
                    return
                }
                self.activeInsertTask = nil
                self.loadingClipId = nil
                if let idx = self.clips.firstIndex(where: { $0.id == clip.id }) {
                    self.tableView.reloadRows(at: [IndexPath(row: idx, section: 0)], with: .none)
                }
                self.textDocumentProxy.insertText(fullText)
                self.statusLabel.text = nil
            } catch {
                guard !Task.isCancelled, gen == self.insertGeneration else { return }
                let host = ExtensionInboxClient.friendlyHostName(baseUrl: config.baseUrl)
                self.statusLabel.text = ExtensionInboxClient.friendlyErrorMessage(error, hostLabel: host)
            }
        }
    }
}

private final class ClipRowCell: UITableViewCell {
    private let iconView = UIImageView()
    private let previewLabel = UILabel()
    private let metaLabel = UILabel()
    private let spinner = UIActivityIndicatorView(style: .medium)

    override init(style: UITableViewCell.CellStyle, reuseIdentifier: String?) {
        super.init(style: style, reuseIdentifier: reuseIdentifier)

        iconView.translatesAutoresizingMaskIntoConstraints = false
        iconView.contentMode = .scaleAspectFit

        previewLabel.translatesAutoresizingMaskIntoConstraints = false
        previewLabel.font = .systemFont(ofSize: 14, weight: .regular)
        previewLabel.numberOfLines = 2
        previewLabel.lineBreakMode = .byTruncatingTail

        metaLabel.translatesAutoresizingMaskIntoConstraints = false
        metaLabel.font = .systemFont(ofSize: 11, weight: .regular)
        metaLabel.numberOfLines = 1

        spinner.translatesAutoresizingMaskIntoConstraints = false
        spinner.hidesWhenStopped = true

        let textStack = UIStackView(arrangedSubviews: [previewLabel, metaLabel])
        textStack.translatesAutoresizingMaskIntoConstraints = false
        textStack.axis = .vertical
        textStack.spacing = 2

        contentView.addSubview(iconView)
        contentView.addSubview(textStack)
        contentView.addSubview(spinner)

        NSLayoutConstraint.activate([
            iconView.leadingAnchor.constraint(equalTo: contentView.leadingAnchor, constant: 12),
            iconView.centerYAnchor.constraint(equalTo: contentView.centerYAnchor),
            iconView.widthAnchor.constraint(equalToConstant: 20),
            iconView.heightAnchor.constraint(equalToConstant: 20),

            textStack.leadingAnchor.constraint(equalTo: iconView.trailingAnchor, constant: 10),
            textStack.topAnchor.constraint(equalTo: contentView.topAnchor, constant: 8),
            textStack.bottomAnchor.constraint(equalTo: contentView.bottomAnchor, constant: -8),
            textStack.trailingAnchor.constraint(lessThanOrEqualTo: spinner.leadingAnchor, constant: -8),

            spinner.trailingAnchor.constraint(equalTo: contentView.trailingAnchor, constant: -12),
            spinner.centerYAnchor.constraint(equalTo: contentView.centerYAnchor),
        ])
    }

    required init?(coder: NSCoder) {
        fatalError("init(coder:) has not been implemented")
    }

    func configure(
        clip: RecentClipSummary,
        isLoading: Bool,
        requiresOpenShelf: Bool,
        tokens: ShelfPaletteTokens
    ) {
        let bg = Self.uiColor(tokens.surfaceContainer)
        backgroundColor = bg
        contentView.backgroundColor = bg
        let selected = UIView()
        selected.backgroundColor = Self.uiColor(tokens.surfaceContainerHigh)
        selectedBackgroundView = selected

        let symbolName: String
        switch clip.kind.lowercased() {
        case "code": symbolName = "chevron.left.forwardslash.chevron.right"
        case "link": symbolName = "link"
        case "colour", "color": symbolName = "paintpalette"
        default: symbolName = "doc.text"
        }
        iconView.image = UIImage(systemName: symbolName)
        iconView.tintColor = Self.uiColor(tokens.onSurfaceVariant)

        let display = (clip.title?.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty == false)
            ? clip.title!
            : clip.previewText
        previewLabel.text = display
        previewLabel.textColor = Self.uiColor(tokens.onSurface)

        if requiresOpenShelf {
            metaLabel.text = "Open Shelf for full clip"
            metaLabel.textColor = Self.uiColor(tokens.primary)
            metaLabel.isHidden = false
        } else if let source = clip.sourceLabel, !source.isEmpty {
            metaLabel.text = source
            metaLabel.textColor = Self.uiColor(tokens.onSurfaceVariant)
            metaLabel.isHidden = false
        } else {
            metaLabel.text = nil
            metaLabel.isHidden = true
        }

        spinner.color = Self.uiColor(tokens.primary)
        if isLoading {
            spinner.startAnimating()
        } else {
            spinner.stopAnimating()
        }
    }

    private static func uiColor(_ argb: UInt32) -> UIColor {
        let a = CGFloat((argb >> 24) & 0xFF) / 255.0
        let r = CGFloat((argb >> 16) & 0xFF) / 255.0
        let g = CGFloat((argb >> 8) & 0xFF) / 255.0
        let b = CGFloat(argb & 0xFF) / 255.0
        return UIColor(red: r, green: g, blue: b, alpha: a)
    }
}
