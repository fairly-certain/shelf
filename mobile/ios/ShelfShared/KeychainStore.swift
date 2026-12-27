import Foundation
import Security

public enum KeychainStoreError: Error, Equatable {
    case unexpectedStatus(OSStatus)
    case encodingFailed
}

/// Storage contract exclusively for Shelf's pairing bearer token.
public protocol TokenStoring: Sendable {
    func saveToken(_ token: String) throws
    func loadToken() throws -> String?
    func deleteToken() throws
}

/// Keychain-backed store exclusively for Shelf's pairing bearer token.
///
/// Uses `kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly` so tokens never sync to iCloud
/// and are never written to `UserDefaults`. Fails loudly on every Keychain error, including
/// `errSecMissingEntitlement`.
public final class KeychainStore: TokenStoring, @unchecked Sendable {
    public static let defaultService = "dev.fairlycertain.shelf.pairing"
    public static let defaultAccount = "bearer-token"

    private let service: String
    private let account: String

    public init(
        service: String = defaultService,
        account: String = defaultAccount
    ) {
        self.service = service
        self.account = account
    }

    public func saveToken(_ token: String) throws {
        guard let data = token.data(using: .utf8) else {
            throw KeychainStoreError.encodingFailed
        }

        let baseQuery: [String: Any] = [
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrService as String: service,
            kSecAttrAccount as String: account,
        ]

        let attributes: [String: Any] = [
            kSecValueData as String: data,
            kSecAttrAccessible as String: kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly,
            kSecAttrSynchronizable as String: kCFBooleanFalse as Any,
        ]

        let status = SecItemUpdate(baseQuery as CFDictionary, attributes as CFDictionary)
        if status == errSecSuccess {
            return
        }

        if status == errSecItemNotFound {
            var insertQuery = baseQuery
            for (key, value) in attributes {
                insertQuery[key] = value
            }
            let addStatus = SecItemAdd(insertQuery as CFDictionary, nil)
            if addStatus == errSecSuccess {
                return
            }
            throw KeychainStoreError.unexpectedStatus(addStatus)
        }

        throw KeychainStoreError.unexpectedStatus(status)
    }

    public func loadToken() throws -> String? {
        let query: [String: Any] = [
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrService as String: service,
            kSecAttrAccount as String: account,
            kSecReturnData as String: kCFBooleanTrue as Any,
            kSecMatchLimit as String: kSecMatchLimitOne,
        ]

        var item: CFTypeRef?
        let status = SecItemCopyMatching(query as CFDictionary, &item)
        if status == errSecSuccess {
            guard let data = item as? Data,
                  let token = String(data: data, encoding: .utf8)
            else {
                return nil
            }
            return token
        }

        if status == errSecItemNotFound {
            return nil
        }

        throw KeychainStoreError.unexpectedStatus(status)
    }

    public func deleteToken() throws {
        let query: [String: Any] = [
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrService as String: service,
            kSecAttrAccount as String: account,
        ]
        let status = SecItemDelete(query as CFDictionary)
        if status == errSecSuccess || status == errSecItemNotFound {
            return
        }
        throw KeychainStoreError.unexpectedStatus(status)
    }
}

/// Strictly non-persistent token store for unit tests and `--demo-fixtures`.
public final class InMemoryTokenStore: TokenStoring, @unchecked Sendable {
    private let lock = NSLock()
    private var token: String?

    public init(initialToken: String? = nil) {
        self.token = initialToken
    }

    public func saveToken(_ token: String) throws {
        lock.withLock { self.token = token }
    }

    public func loadToken() throws -> String? {
        lock.withLock { token }
    }

    public func deleteToken() throws {
        lock.withLock { token = nil }
    }
}
