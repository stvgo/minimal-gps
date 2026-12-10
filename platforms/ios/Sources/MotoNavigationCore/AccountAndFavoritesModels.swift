import CryptoKit
import Foundation
import Security

public struct UserProfile: Codable, Equatable, Sendable {
    public let id: String
    public let email: String
    public let name: String
    public let avatarURL: String?
    public let createdAtMs: UInt64
    public let lastLoginAtMs: UInt64

    public init(
        id: String,
        email: String,
        name: String,
        avatarURL: String? = nil,
        createdAtMs: UInt64 = 0,
        lastLoginAtMs: UInt64 = 0
    ) {
        self.id = id
        self.email = email
        self.name = name
        self.avatarURL = avatarURL
        self.createdAtMs = createdAtMs
        self.lastLoginAtMs = lastLoginAtMs
    }

    enum CodingKeys: String, CodingKey {
        case id
        case email
        case name
        case avatarURL = "avatar_url"
        case createdAtMs = "created_at_ms"
        case lastLoginAtMs = "last_login_at_ms"
    }
}

public struct AuthExchangeRequest: Encodable, Sendable {
    public let ticket: String
    public let codeVerifier: String

    public init(ticket: String, codeVerifier: String) {
        self.ticket = ticket
        self.codeVerifier = codeVerifier
    }

    enum CodingKeys: String, CodingKey {
        case ticket
        case codeVerifier = "code_verifier"
    }
}

public struct AuthSessionEnvelope: Decodable, Sendable {
    public let protocolVersion: Int
    public let accessToken: String
    public let expiresAtMs: UInt64
    public let user: UserProfile

    enum CodingKeys: String, CodingKey {
        case protocolVersion = "protocol_version"
        case accessToken = "access_token"
        case expiresAtMs = "expires_at_ms"
        case user
    }
}

public struct AuthMeEnvelope: Decodable, Sendable {
    public let protocolVersion: Int
    public let user: UserProfile
    public let refreshedToken: String?
    public let expiresAtMs: UInt64?

    enum CodingKeys: String, CodingKey {
        case protocolVersion = "protocol_version"
        case user
        case refreshedToken = "refreshed_token"
        case expiresAtMs = "expires_at_ms"
    }
}

public struct FavoriteAddress: Codable, Equatable, Identifiable, Sendable {
    public let id: String
    public let label: String
    public let icon: String
    public let placeID: String
    public let placeName: String
    public let address: String
    public let city: String
    public let district: String
    public let displayArea: String
    public let location: WGS84Point
    public let sortOrder: Int
    public let createdAtMs: UInt64
    public let updatedAtMs: UInt64

    public init(
        id: String,
        label: String,
        icon: String = "star",
        placeID: String = "",
        placeName: String,
        address: String = "",
        city: String = "",
        district: String = "",
        displayArea: String = "",
        location: WGS84Point,
        sortOrder: Int = 0,
        createdAtMs: UInt64 = 0,
        updatedAtMs: UInt64 = 0
    ) {
        self.id = id
        self.label = label
        self.icon = icon
        self.placeID = placeID
        self.placeName = placeName
        self.address = address
        self.city = city
        self.district = district
        self.displayArea = displayArea
        self.location = location
        self.sortOrder = sortOrder
        self.createdAtMs = createdAtMs
        self.updatedAtMs = updatedAtMs
    }

    enum CodingKeys: String, CodingKey {
        case id
        case label
        case icon
        case placeID = "place_id"
        case placeName = "place_name"
        case address
        case city
        case district
        case displayArea = "display_area"
        case location
        case sortOrder = "sort_order"
        case createdAtMs = "created_at_ms"
        case updatedAtMs = "updated_at_ms"
    }
}

public struct CreateFavoriteRequest: Encodable, Sendable {
    public let label: String
    public let icon: String
    public let placeID: String?
    public let placeName: String
    public let address: String?
    public let city: String?
    public let district: String?
    public let displayArea: String?
    public let location: WGS84Point
    public let sortOrder: Int?

    public init(
        label: String,
        icon: String = "star",
        placeID: String? = nil,
        placeName: String,
        address: String? = nil,
        city: String? = nil,
        district: String? = nil,
        displayArea: String? = nil,
        location: WGS84Point,
        sortOrder: Int? = nil
    ) {
        self.label = label
        self.icon = icon
        self.placeID = placeID
        self.placeName = placeName
        self.address = address
        self.city = city
        self.district = district
        self.displayArea = displayArea
        self.location = location
        self.sortOrder = sortOrder
    }

    enum CodingKeys: String, CodingKey {
        case label
        case icon
        case placeID = "place_id"
        case placeName = "place_name"
        case address
        case city
        case district
        case displayArea = "display_area"
        case location
        case sortOrder = "sort_order"
    }
}

public struct UpdateFavoriteRequest: Encodable, Sendable {
    public let label: String?
    public let icon: String?
    public let sortOrder: Int?

    public init(label: String? = nil, icon: String? = nil, sortOrder: Int? = nil) {
        self.label = label
        self.icon = icon
        self.sortOrder = sortOrder
    }

    enum CodingKeys: String, CodingKey {
        case label
        case icon
        case sortOrder = "sort_order"
    }
}

public struct FavoritesListEnvelope: Decodable, Sendable {
    public let protocolVersion: Int
    public let favorites: [FavoriteAddress]

    enum CodingKeys: String, CodingKey {
        case protocolVersion = "protocol_version"
        case favorites
    }
}

public struct FavoriteEnvelope: Decodable, Sendable {
    public let protocolVersion: Int
    public let favorite: FavoriteAddress

    enum CodingKeys: String, CodingKey {
        case protocolVersion = "protocol_version"
        case favorite
    }
}

public enum AuthCallbackOutcome: Equatable, Sendable {
    case ticket(String)
    case failure(String)
    case ignored
}

public enum AuthPKCEHelper {
    public static let callbackScheme = "motogps"
    public static let appRedirectURI = "motogps://auth/callback"

    public static func generateCodeVerifier() -> String {
        var bytes = [UInt8](repeating: 0, count: 32)
        _ = SecRandomCopyBytes(kSecRandomDefault, bytes.count, &bytes)
        return base64URLNoPadding(Data(bytes))
    }

    public static func codeChallengeS256(for verifier: String) -> String {
        let digest = SHA256.hash(data: Data(verifier.utf8))
        return base64URLNoPadding(Data(digest))
    }

    public static func buildGoogleStartURL(gatewayBaseURL: URL, codeChallenge: String) -> URL? {
        let endpoint = gatewayBaseURL.appendingPathComponent("v1/auth/google/start")
        guard var components = URLComponents(url: endpoint, resolvingAgainstBaseURL: false) else {
            return nil
        }
        components.queryItems = [
            URLQueryItem(name: "app_redirect", value: appRedirectURI),
            URLQueryItem(name: "code_challenge", value: codeChallenge),
            URLQueryItem(name: "code_challenge_method", value: "S256"),
            URLQueryItem(name: "platform", value: "ios"),
        ]
        return components.url
    }

    public static func parseCallbackURL(_ url: URL) -> AuthCallbackOutcome {
        guard url.scheme?.lowercased() == callbackScheme,
              url.host?.lowercased() == "auth",
              url.path.hasPrefix("/callback"),
              let components = URLComponents(url: url, resolvingAgainstBaseURL: false)
        else {
            return .ignored
        }
        let items = components.queryItems ?? []
        if let error = items.first(where: { $0.name == "error" })?.value, !error.isEmpty {
            return .failure(error)
        }
        if let ticket = items.first(where: { $0.name == "ticket" })?.value, !ticket.isEmpty {
            return .ticket(ticket)
        }
        return .failure("missing_ticket")
    }

    public static func localizedErrorMessage(for errorCode: String) -> String {
        switch errorCode {
        case "cancelled":
            return "Inicio de sesión cancelado."
        case "account_not_allowed":
            return "Tu cuenta de Google no está autorizada en este servidor."
        case "expired_state":
            return "La sesión tardó demasiado. Inténtalo nuevamente."
        case "email_unverified":
            return "Tu correo de Google no está verificado."
        default:
            return "No se pudo completar el inicio de sesión con Google (\(errorCode))."
        }
    }

    private static func base64URLNoPadding(_ data: Data) -> String {
        data.base64EncodedString()
            .replacingOccurrences(of: "+", with: "-")
            .replacingOccurrences(of: "/", with: "_")
            .replacingOccurrences(of: "=", with: "")
    }
}
