import Foundation

struct Dashboard: Decodable {
    struct HubInfo: Decodable {
        let name: String
        let version: String
    }

    let hub: HubInfo
    let latestVersion: String?
    let accounts: [Account]
    let machines: [Machine]
}

struct LocalUpdates: Decodable {
    let latestVersion: String?
    let machines: [Machine]
}

struct FoundHubs: Decodable {
    let hubs: [FoundHub]
}

struct FoundHub: Decodable, Identifiable {
    let name: String
    let address: String
    let guest: Bool?
    let owner: String?

    var id: String { address }

    var linkTitle: String {
        guard guest == true else { return "Link to \(name)" }
        return owner.map { "Join \($0)'s hub as a guest" } ?? "Join \(name) as a guest"
    }
}

struct Account: Decodable, Identifiable {
    let id: String
    let provider: String
    let enabled: Bool
    let allowOverage: Bool
    let needsLogin: String?
    let billingBlocked: String?
    let cooldowns: [Cooldown]
    let usage: Usage
}

struct Cooldown: Decodable {
    let scope: String
    let until: Date
    let reason: String
}

struct Usage: Decodable {
    struct ExtraUsage: Decodable {
        let enabled: Bool
    }

    let windows: [UsageWindow]
    let overageInUse: Bool
    let extraUsage: ExtraUsage?
    let updatedAt: Date?
}

struct UsageWindow: Decodable, Identifiable {
    let key: String
    let usedPct: Double
    let resetsAt: Date?
    let durationSecs: Int?
    let modelScope: String?

    var id: String { key }
}

struct Machine: Decodable {
    struct Update: Decodable {
        let state: String
        let version: String
        let error: String?
    }

    let hostname: String
    let version: String
    let role: String
    let online: Bool
    let outdated: Bool
    let update: Update?
    let guest: Bool?
    let id: String?
    let user: String?
    let access: String?

    var isUpdating: Bool {
        update.map { $0.state != "failed" } ?? false
    }
}

struct NodeInfo: Decodable {
    struct Link: Decodable {
        let connected: Bool
        let lastError: String?
    }

    struct Access: Decodable {
        let state: String
        let owner: String?
    }

    let hub: String
    let hostname: String
    let hubLink: Link
    let guest: Bool?
    let access: Access?
    let guestUpdates: LocalUpdates?

    var notApproved: Bool {
        access.map { $0.state != "approved" } ?? false
    }

    var owner: String? {
        access?.owner
    }
}

enum Fetched {
    case answered(status: Int, body: Data)
    case unreachable
}

struct Local {
    let configDir: URL
    let launchAgents: URL
    let cli: URL
    let devCopy: Bool

    static func fromEnvironment(bundle: URL) -> Local {
        let env = ProcessInfo.processInfo.environment
        let home = FileManager.default.homeDirectoryForCurrentUser
        let configDir: URL
        if let base = env["CONFLUX_HOME"] {
            configDir = URL(fileURLWithPath: base).appendingPathComponent("config")
        } else {
            let xdg = env["XDG_CONFIG_HOME"].map { URL(fileURLWithPath: $0) } ?? home.appendingPathComponent(".config")
            configDir = xdg.appendingPathComponent("conflux")
        }
        return Local(
            configDir: configDir,
            launchAgents: home.appendingPathComponent("Library/LaunchAgents"),
            cli: bundle.appendingPathComponent("Contents/Helpers/conflux"),
            devCopy: env["CONFLUX_HOME"] != nil
        )
    }

    func config(_ key: String) -> String? {
        let text = (try? String(contentsOf: configDir.appendingPathComponent("config.toml"), encoding: .utf8)) ?? ""
        for line in text.split(separator: "\n") {
            let parts = line.split(separator: "=", maxSplits: 1).map { $0.trimmingCharacters(in: .whitespaces) }
            guard parts.count == 2, parts[0] == key else { continue }
            if let quote = parts[1].first, "\"'".contains(quote) {
                return String(parts[1].dropFirst().prefix { $0 != quote })
            }
            return parts[1].prefix { $0 != "#" }.trimmingCharacters(in: .whitespaces)
        }
        return nil
    }

    var port: Int {
        config("port").flatMap(Int.init) ?? 8317
    }

    var routing: Bool? {
        guard let data = try? Data(contentsOf: configDir.appendingPathComponent("joined.json")),
              let joined = try? JSONSerialization.jsonObject(with: data) as? [String: Any]
        else { return nil }
        return joined["active"] as? Bool
    }

    var serviceInstalled: Bool {
        !devCopy && FileManager.default.fileExists(atPath: servicePlist.path)
    }

    var servicePlist: URL {
        launchAgents.appendingPathComponent("dev.conflux.plist")
    }

    var serviceTarget: String {
        "gui/\(getuid())/dev.conflux"
    }

    func base(port: Int) -> URL {
        URL(string: "http://127.0.0.1:\(port)")!
    }
}

enum Command {
    struct Failure: LocalizedError {
        let message: String
        var errorDescription: String? { message }
    }

    static func run(_ executable: URL, _ arguments: [String]) async throws -> String {
        try await Task.detached {
            let process = Process()
            let output = Pipe()
            process.executableURL = executable
            process.arguments = arguments
            process.standardInput = FileHandle.nullDevice
            process.standardOutput = output
            process.standardError = output
            try process.run()
            let data = output.fileHandleForReading.readDataToEndOfFile()
            process.waitUntilExit()
            let text = String(decoding: data, as: UTF8.self).trimmingCharacters(in: .whitespacesAndNewlines)
            guard process.terminationStatus == 0 else {
                let last = text.split(separator: "\n").last.map(String.init)
                throw Failure(message: last ?? "\(executable.lastPathComponent) failed")
            }
            return text
        }.value
    }
}

enum JSON {
    static let decoder: JSONDecoder = {
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        decoder.dateDecodingStrategy = .custom { decoder in
            let text = try decoder.singleValueContainer().decode(String.self)
            guard let date = parseDate(text) else {
                throw DecodingError.dataCorrupted(.init(codingPath: decoder.codingPath, debugDescription: "bad date \(text)"))
            }
            return date
        }
        return decoder
    }()

    static func parseDate(_ text: String) -> Date? {
        var trimmed = text
        if let dot = text.firstIndex(of: "."),
           let zone = text[dot...].firstIndex(where: { $0 == "Z" || $0 == "+" || $0 == "-" })
        {
            trimmed = String(text[..<dot]) + String(text[zone...])
        }
        return ISO8601DateFormatter().date(from: trimmed)
    }
}
