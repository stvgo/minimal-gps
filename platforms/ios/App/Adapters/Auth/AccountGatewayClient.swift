import AuthenticationServices
import Foundation
import MotoNavigationCore
import Security
import UIKit

enum AccountGatewayError: LocalizedError, Equatable {
    case invalidEndpoint
    case unauthorized(String)
    case rejected(code: String, message: String)
    case invalidResponse
    case cancelled

    var errorDescription: String? {
        switch self {
        case .invalidEndpoint:
            return "Dirección del servidor no válida."
        case let .unauthorized(message):
            return message
        case let .rejected(_, message):
            return message
        case .invalidResponse:
            return "El servidor devolvió una respuesta no válida."
        case .cancelled:
            return "Inicio de sesión cancelado."
        }
    }
}

final class LockedTokenBox: @unchecked Sendable {
    private let lock = NSLock()
    private var storedToken: String?

    init(token: String? = nil) {
        self.storedToken = token
    }

    var token: String? {
        get { lock.withLock { storedToken } }
        set { lock.withLock { storedToken = newValue } }
    }
}

enum KeychainTokenStore {
    private static let service = "org.example.motogps.auth"
    private static let account = "session-token"
    private static let fallbackKey = "MotoGPS.AuthTokenFallback.v1"

    static func load() -> String? {
        let query: [String: Any] = [
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrService as String: service,
            kSecAttrAccount as String: account,
            kSecReturnData as String: true,
            kSecMatchLimit as String: kSecMatchLimitOne,
        ]
        var result: AnyObject?
        let status = SecItemCopyMatching(query as CFDictionary, &result)
        if status == errSecSuccess,
           let data = result as? Data,
           let value = String(data: data, encoding: .utf8),
           !value.isEmpty
        {
            return value
        }
        return UserDefaults.standard.string(forKey: fallbackKey)?.trimmingCharacters(in: .whitespacesAndNewlines)
            .nilIfEmpty
    }

    static func save(_ token: String) {
        let data = Data(token.utf8)
        let query: [String: Any] = [
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrService as String: service,
            kSecAttrAccount as String: account,
        ]
        SecItemDelete(query as CFDictionary)
        var addQuery = query
        addQuery[kSecValueData as String] = data
        addQuery[kSecAttrAccessible as String] = kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly
        let status = SecItemAdd(addQuery as CFDictionary, nil)
        if status == errSecSuccess {
            UserDefaults.standard.removeObject(forKey: fallbackKey)
        } else {
            UserDefaults.standard.set(token, forKey: fallbackKey)
        }
    }

    static func clear() {
        let query: [String: Any] = [
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrService as String: service,
            kSecAttrAccount as String: account,
        ]
        SecItemDelete(query as CFDictionary)
        UserDefaults.standard.removeObject(forKey: fallbackKey)
    }
}

private extension String {
    var nilIfEmpty: String? {
        isEmpty ? nil : self
    }
}

@MainActor
final class GoogleWebAuthSession: NSObject {
    private var activeSession: ASWebAuthenticationSession?

    func authenticate(url: URL) async throws -> String {
        try await withCheckedThrowingContinuation { continuation in
            let session = ASWebAuthenticationSession(
                url: url,
                callbackURLScheme: AuthPKCEHelper.callbackScheme
            ) { [weak self] callbackURL, error in
                Task { @MainActor in
                    self?.activeSession = nil
                    if let error {
                        if let authError = error as? ASWebAuthenticationSessionError,
                           authError.code == .canceledLogin
                        {
                            continuation.resume(throwing: AccountGatewayError.cancelled)
                        } else {
                            continuation.resume(throwing: error)
                        }
                        return
                    }
                    guard let callbackURL else {
                        continuation.resume(throwing: AccountGatewayError.invalidResponse)
                        return
                    }
                    switch AuthPKCEHelper.parseCallbackURL(callbackURL) {
                    case let .ticket(ticket):
                        continuation.resume(returning: ticket)
                    case let .failure(code):
                        continuation.resume(
                            throwing: AccountGatewayError.rejected(
                                code: code,
                                message: AuthPKCEHelper.localizedErrorMessage(for: code)
                            )
                        )
                    case .ignored:
                        continuation.resume(throwing: AccountGatewayError.invalidResponse)
                    }
                }
            }
            session.presentationContextProvider = self
            session.prefersEphemeralWebBrowserSession = false
            self.activeSession = session
            if !session.start() {
                self.activeSession = nil
                continuation.resume(throwing: AccountGatewayError.invalidEndpoint)
            }
        }
    }
}

extension GoogleWebAuthSession: @preconcurrency ASWebAuthenticationPresentationContextProviding {
    func presentationAnchor(for session: ASWebAuthenticationSession) -> ASPresentationAnchor {
        UIApplication.shared.connectedScenes
            .compactMap { $0 as? UIWindowScene }
            .flatMap(\.windows)
            .first(where: \.isKeyWindow)
            ?? ASPresentationAnchor()
    }
}

private struct AccountFailureEnvelope: Decodable {
    let error: AccountFailure
}

private struct AccountFailure: Decodable {
    let code: String
    let message: String
}

final class AccountGatewayClient: @unchecked Sendable {
    private let baseURL: URL
    private let session: URLSession
    private let encoder = JSONEncoder()
    private let decoder = JSONDecoder()

    init(baseURL: URL, session: URLSession = .shared) {
        self.baseURL = baseURL
        self.session = session
    }

    func exchangeAuthTicket(ticket: String, codeVerifier: String) async throws -> AuthSessionEnvelope {
        let body = AuthExchangeRequest(ticket: ticket, codeVerifier: codeVerifier)
        let request = try makeRequest(path: "v1/auth/exchange", method: "POST", body: body)
        return try await send(request, decode: AuthSessionEnvelope.self)
    }

    func fetchMe(token: String) async throws -> AuthMeEnvelope {
        let request = try makeRequest(path: "v1/auth/me", method: "GET", token: token)
        return try await send(request, decode: AuthMeEnvelope.self)
    }

    func listFavorites(token: String) async throws -> [FavoriteAddress] {
        let request = try makeRequest(path: "v1/favorites", method: "GET", token: token)
        let envelope = try await send(request, decode: FavoritesListEnvelope.self)
        return envelope.favorites.filter { $0.location.isValid }
    }

    func createFavorite(_ body: CreateFavoriteRequest, token: String) async throws -> FavoriteAddress {
        let request = try makeRequest(path: "v1/favorites", method: "POST", body: body, token: token)
        let envelope = try await send(request, decode: FavoriteEnvelope.self)
        return envelope.favorite
    }

    func updateFavorite(id: String, _ body: UpdateFavoriteRequest, token: String) async throws -> FavoriteAddress {
        let request = try makeRequest(path: "v1/favorites/\(id)", method: "PATCH", body: body, token: token)
        let envelope = try await send(request, decode: FavoriteEnvelope.self)
        return envelope.favorite
    }

    func deleteFavorite(id: String, token: String) async throws {
        let request = try makeRequest(path: "v1/favorites/\(id)", method: "DELETE", token: token)
        let (data, response) = try await session.data(for: request)
        guard let http = response as? HTTPURLResponse else {
            throw AccountGatewayError.invalidResponse
        }
        guard (200 ..< 300).contains(http.statusCode) else {
            throw decodeError(statusCode: http.statusCode, data: data)
        }
    }

    private func makeRequest(path: String, method: String, token: String? = nil) throws -> URLRequest {
        let endpoint = baseURL.appending(path: path)
        guard endpoint.scheme == "https" || endpoint.host == "127.0.0.1" || endpoint.host == "localhost" else {
            throw AccountGatewayError.invalidEndpoint
        }
        var request = URLRequest(url: endpoint)
        request.httpMethod = method
        request.timeoutInterval = 12
        request.setValue("application/json", forHTTPHeaderField: "Accept")
        if let token, !token.isEmpty {
            request.setValue("Bearer \(token)", forHTTPHeaderField: "Authorization")
        }
        return request
    }

    private func makeRequest<Body: Encodable>(
        path: String,
        method: String,
        body: Body,
        token: String? = nil
    ) throws -> URLRequest {
        var request = try makeRequest(path: path, method: method, token: token)
        request.setValue("application/json", forHTTPHeaderField: "Content-Type")
        request.httpBody = try encoder.encode(body)
        return request
    }

    private func send<Response: Decodable>(_ request: URLRequest, decode type: Response.Type) async throws -> Response {
        let (data, response) = try await session.data(for: request)
        guard let http = response as? HTTPURLResponse else {
            throw AccountGatewayError.invalidResponse
        }
        guard (200 ..< 300).contains(http.statusCode) else {
            throw decodeError(statusCode: http.statusCode, data: data)
        }
        return try decoder.decode(Response.self, from: data)
    }

    private func decodeError(statusCode: Int, data: Data) -> AccountGatewayError {
        let failure = try? decoder.decode(AccountFailureEnvelope.self, from: data)
        if statusCode == 401 {
            return .unauthorized(failure?.error.message ?? "Tu sesión expiró. Vuelve a iniciar sesión.")
        }
        if let failure {
            return .rejected(code: failure.error.code, message: failure.error.message)
        }
        return .invalidResponse
    }
}
