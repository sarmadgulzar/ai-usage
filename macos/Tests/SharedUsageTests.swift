import Foundation

@main
enum SharedUsageTests {
    static func main() throws {
        let now = Date(timeIntervalSince1970: 1_800_000_000)
        let snapshot = UsageSnapshot(title: "AI 5h 88% · W —", details: [],
            fiveHour: UsageWindow(remainingPercent: 88, resetsAt: now.addingTimeInterval(120).timeIntervalSince1970),
            weekly: UsageWindow(remainingPercent: nil, resetsAt: nil))
        let cache = WidgetCache(provider: .codex, snapshot: snapshot, updatedAt: now, refreshFailed: false)
        assert(!cache.isStale(at: now))
        assert(cache.isStale(at: now.addingTimeInterval(120)), "Reset must invalidate cached usage")
        let noReset = WidgetCache(provider: .codex,
            snapshot: UsageSnapshot(title: "", details: [], fiveHour: nil, weekly: nil),
            updatedAt: now, refreshFailed: false)
        assert(!noReset.isStale(at: now.addingTimeInterval(299)))
        assert(noReset.isStale(at: now.addingTimeInterval(300)), "Stopped app must become stale")
        let failed = WidgetCache(provider: .codex, snapshot: snapshot, updatedAt: now, refreshFailed: true)
        assert(failed.isStale(at: now), "Failed refresh must immediately mark retained usage stale")
        assert(WidgetCache(provider: .codex, snapshot: nil, updatedAt: nil, refreshFailed: false).isStale(at: now))

        assert(cache.needsReload(comparedTo: nil, at: now, lastReload: nil))
        assert(!cache.needsReload(comparedTo: cache, at: now.addingTimeInterval(60), lastReload: now))
        let fetchedAgain = WidgetCache(provider: .codex, snapshot: snapshot, updatedAt: now.addingTimeInterval(60),
            refreshFailed: false)
        assert(fetchedAgain.needsReload(comparedTo: cache, at: now.addingTimeInterval(60), lastReload: now),
               "A fresh fetch must update the widget timestamp even when quotas are unchanged")
        assert(failed.needsReload(comparedTo: failed, at: now, lastReload: now, force: true),
               "Manual refresh must reload even when a repeated failure preserves the same cache")
        assert(failed.needsReload(comparedTo: cache, at: now, lastReload: now))
        assert(cache.needsReload(comparedTo: failed, at: now, lastReload: now))
        assert(cache.needsReload(comparedTo: cache, at: now.addingTimeInterval(300), lastReload: now))
        let changed = WidgetCache(provider: .codex, snapshot: UsageSnapshot(title: "", details: [],
            fiveHour: UsageWindow(remainingPercent: 80, resetsAt: snapshot.fiveHour?.resetsAt), weekly: snapshot.weekly),
            updatedAt: now, refreshFailed: false)
        assert(changed.needsReload(comparedTo: cache, at: now, lastReload: now))
        let switched = WidgetCache(provider: .claude, snapshot: snapshot, updatedAt: now, refreshFailed: false)
        assert(switched.needsReload(comparedTo: cache, at: now, lastReload: now),
               "Switching providers must relabel the widget even if figures match")

        let suite = "AIUsageTests.\(UUID().uuidString)"
        let defaults = UserDefaults(suiteName: suite)!
        defer { defaults.removePersistentDomain(forName: suite) }
        assert(AIProvider.stored(in: defaults) == .codex, "Existing users keep seeing Codex")
        defaults.set("claude", forKey: AIProvider.defaultsKey)
        assert(AIProvider.stored(in: defaults) == .claude)
        defaults.set("gemini", forKey: AIProvider.defaultsKey)
        assert(AIProvider.stored(in: defaults) == .codex, "Unknown choices fall back to Codex")

        let directory = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: directory) }
        let url = directory.appendingPathComponent("usage.json")
        assert(WidgetStore.read(from: url) == nil)
        try WidgetStore.write(cache, to: url)
        let loaded = WidgetStore.read(from: url)!
        assert(loaded.snapshot?.fiveHour == snapshot.fiveHour)
        assert(loaded.snapshot?.weekly?.remainingPercent == nil, "Missing quota must remain unknown")
        assert(loaded.updatedAt == now)
        assert(loaded.selectedProvider == .codex)
        try WidgetStore.write(switched, to: url)
        assert(WidgetStore.read(from: url)?.selectedProvider == .claude)
        var legacy = try JSONSerialization.jsonObject(with: JSONEncoder().encode(cache)) as! [String: Any]
        legacy.removeValue(forKey: "provider")
        try JSONSerialization.data(withJSONObject: legacy).write(to: url)
        assert(WidgetStore.read(from: url)?.selectedProvider == .codex,
               "Caches written before provider selection must still load as Codex")
        try WidgetStore.write(failed, to: url)
        assert(WidgetStore.read(from: url)?.refreshFailed == true)
        try Data("bad json".utf8).write(to: url)
        assert(WidgetStore.read(from: url) == nil)
        var futureVersion = try JSONSerialization.jsonObject(with: JSONEncoder().encode(cache)) as! [String: Any]
        futureVersion["version"] = 2
        try JSONSerialization.data(withJSONObject: futureVersion).write(to: url)
        assert(WidgetStore.read(from: url) == nil, "Unknown cache versions must be rejected")
        print("Shared usage tests passed")
    }
}
