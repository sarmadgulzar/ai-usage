import Foundation

enum AIProvider: String, Codable, CaseIterable {
    case codex, claude

    static let defaultsKey = "provider"

    var displayName: String {
        switch self {
        case .codex: return "Codex"
        case .claude: return "Claude"
        }
    }

    /// Minimum time between automatic checks. Claude rate limits its usage
    /// endpoint, so it is polled far less often than Codex.
    var refreshInterval: TimeInterval {
        switch self {
        case .codex: return 60
        case .claude: return 5 * 60
        }
    }

    /// How long fetched figures count as current, allowing for a missed check.
    var staleAfter: TimeInterval {
        switch self {
        case .codex: return 5 * 60
        case .claude: return 15 * 60
        }
    }

    var refreshDescription: String {
        switch self {
        case .codex: return "every minute"
        case .claude: return "every 5 minutes"
        }
    }

    /// Unknown or missing choices fall back to Codex, the original provider.
    static func stored(in defaults: UserDefaults = .standard) -> AIProvider {
        defaults.string(forKey: defaultsKey).flatMap(AIProvider.init(rawValue:)) ?? .codex
    }
}

/// Decides when the menu bar app may fetch one provider's usage.
struct RefreshSchedule {
    /// Waits after consecutive rate limits: 5, 10, 20, then 30 minutes.
    static let backoff: [TimeInterval] = [5 * 60, 10 * 60, 20 * 60, 30 * 60]
    // Timer ticks drift slightly; don't skip a check over a few seconds.
    static let tolerance: TimeInterval = 5

    private(set) var lastAttempt: Date?
    private(set) var blockedUntil: Date?
    private var consecutiveRateLimits = 0

    func isBlocked(at date: Date) -> Bool {
        blockedUntil.map { date < $0 } ?? false
    }

    /// Manual requests skip the polling interval but never a rate-limit backoff.
    func allowsFetch(at date: Date, interval: TimeInterval, manual: Bool) -> Bool {
        if isBlocked(at: date) { return false }
        if manual { return true }
        guard let lastAttempt else { return true }
        return date.timeIntervalSince(lastAttempt) >= interval - Self.tolerance
    }

    mutating func recordAttempt(at date: Date) {
        lastAttempt = date
    }

    mutating func recordSuccess() {
        consecutiveRateLimits = 0
        blockedUntil = nil
    }

    mutating func recordRateLimit(at date: Date, retryAfter: TimeInterval?) {
        let step = Self.backoff[min(consecutiveRateLimits, Self.backoff.count - 1)]
        consecutiveRateLimits += 1
        blockedUntil = date.addingTimeInterval(max(step, retryAfter ?? 0))
    }
}

struct UsageWindow: Codable, Equatable {
    let remainingPercent: Double?
    let resetsAt: Double?

    var resetDate: Date? { resetsAt.map(Date.init(timeIntervalSince1970:)) }
}

struct UsageSnapshot: Codable {
    let title: String
    let details: [String]
    let fiveHour: UsageWindow?
    let weekly: UsageWindow?
}

// Only allowance data crosses into the sandboxed widget, never credentials or
// CLI diagnostics. The menu bar app remains responsible for fetching usage.
struct WidgetCache: Codable {
    static let kind = "AIUsageWidget"
    static let staleInterval: TimeInterval = 5 * 60
    let version: Int
    // Optional so caches written before Claude support decode as Codex.
    private let provider: AIProvider?
    let snapshot: UsageSnapshot?
    let updatedAt: Date?
    let refreshFailed: Bool

    init(provider: AIProvider, snapshot: UsageSnapshot?, updatedAt: Date?, refreshFailed: Bool) {
        version = 1
        self.provider = provider
        self.snapshot = snapshot
        self.updatedAt = updatedAt
        self.refreshFailed = refreshFailed
    }

    var selectedProvider: AIProvider { provider ?? .codex }

    var expiresAt: Date? {
        guard let updatedAt else { return nil }
        let resets = [snapshot?.fiveHour?.resetDate, snapshot?.weekly?.resetDate].compactMap { $0 }
        return ([updatedAt.addingTimeInterval(selectedProvider.staleAfter)] + resets).min()
    }

    func isStale(at date: Date) -> Bool {
        refreshFailed || expiresAt.map { date >= $0 } ?? true
    }

    func needsReload(comparedTo previous: WidgetCache?, at date: Date, lastReload: Date?, force: Bool = false) -> Bool {
        if force { return true }
        guard let previous, let lastReload else { return true }
        // The fetch timestamp is visible widget data, even when allowances
        // haven't changed. Publish each successful fetch, not just quota changes.
        return updatedAt != previous.updatedAt
            || selectedProvider != previous.selectedProvider
            || snapshot?.fiveHour != previous.snapshot?.fiveHour
            || snapshot?.weekly != previous.snapshot?.weekly
            || refreshFailed != previous.refreshFailed
            || isStale(at: date) != previous.isStale(at: date)
            || date.timeIntervalSince(lastReload) >= Self.staleInterval
    }
}

enum WidgetStore {
    static func sharedURL() throws -> URL {
        guard let group = Bundle.main.object(forInfoDictionaryKey: "AIUsageAppGroup") as? String,
              let container = FileManager.default.containerURL(forSecurityApplicationGroupIdentifier: group) else {
            throw NSError(domain: "AIUsage.Widget", code: 1, userInfo: [
                NSLocalizedDescriptionKey: "Cannot access the widget app group. Rebuild with an Apple signing identity."
            ])
        }
        return container.appendingPathComponent("usage.json")
    }

    static func read(from url: URL) -> WidgetCache? {
        guard let data = try? Data(contentsOf: url),
              let cache = try? JSONDecoder().decode(WidgetCache.self, from: data),
              cache.version == 1 else { return nil }
        return cache
    }

    static func write(_ cache: WidgetCache, to url: URL) throws {
        try FileManager.default.createDirectory(at: url.deletingLastPathComponent(), withIntermediateDirectories: true)
        try JSONEncoder().encode(cache).write(to: url, options: .atomic)
    }
}
