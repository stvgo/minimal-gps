import Foundation
import MotoNavigationCore

enum AmapGatewayError: LocalizedError {
    case invalidEndpoint
    case rejected(code: String, message: String)
    case invalidResponse

    var errorDescription: String? {
        switch self {
        case .invalidEndpoint:
            "Dirección del servidor de rutas no válida"
        case let .rejected(code, message):
            "\(message) (\(code))"
        case .invalidResponse:
            "El servidor de rutas devolvió una respuesta no válida"
        }
    }
}

/// Calls the project's own gateway. It never accepts or transports an AMap API key.
final class AmapGatewayRouteProvider: NavigationRouteProviding, @unchecked Sendable {
    private let baseURL: URL
    private let session: URLSession
    private let tokenProvider: @Sendable () -> String?
    private let encoder = JSONEncoder()
    private let decoder = JSONDecoder()

    init(
        baseURL: URL,
        session: URLSession = .shared,
        tokenProvider: @escaping @Sendable () -> String? = { nil }
    ) {
        self.baseURL = baseURL
        self.session = session
        self.tokenProvider = tokenProvider
    }

    func route(for request: RouteRequest) async throws -> RouteEnvelope {
        let endpoint = baseURL.appending(path: "v1/routes")
        guard endpoint.scheme == "https" || endpoint.host == "127.0.0.1" || endpoint.host == "localhost" else {
            throw AmapGatewayError.invalidEndpoint
        }

        var urlRequest = URLRequest(url: endpoint)
        urlRequest.httpMethod = "POST"
        urlRequest.timeoutInterval = 15
        urlRequest.setValue("application/json", forHTTPHeaderField: "Content-Type")
        urlRequest.setValue("application/json", forHTTPHeaderField: "Accept")
        if let token = tokenProvider(), !token.isEmpty {
            urlRequest.setValue("Bearer \(token)", forHTTPHeaderField: "Authorization")
        }
        urlRequest.httpBody = try encoder.encode(request)

        let (data, response) = try await session.data(for: urlRequest)
        guard let http = response as? HTTPURLResponse else {
            throw AmapGatewayError.invalidResponse
        }
        guard (200 ..< 300).contains(http.statusCode) else {
            if let failure = try? decoder.decode(GatewayFailureEnvelope.self, from: data) {
                throw AmapGatewayError.rejected(
                    code: failure.error.code,
                    message: failure.error.message
                )
            }
            throw AmapGatewayError.invalidResponse
        }
        return try decoder.decode(RouteEnvelope.self, from: data)
    }

    /// Fetches the candidate routes used by the confirmation screen. New
    /// gateways expose all AMap alternatives at `/v1/route-options`; older
    /// gateways are still usable and fall back to their single `/v1/routes`
    /// result. A missing alternatives endpoint is therefore not allowed to
    /// make normal navigation unavailable during a staggered deployment.
    func routeOptions(for request: RouteRequest) async throws -> [RoutePlan] {
        let endpoint = baseURL.appending(path: "v1/route-options")
        guard endpoint.scheme == "https" || endpoint.host == "127.0.0.1" || endpoint.host == "localhost" else {
            throw AmapGatewayError.invalidEndpoint
        }

        var urlRequest = URLRequest(url: endpoint)
        urlRequest.httpMethod = "POST"
        urlRequest.timeoutInterval = 15
        urlRequest.setValue("application/json", forHTTPHeaderField: "Content-Type")
        urlRequest.setValue("application/json", forHTTPHeaderField: "Accept")
        if let token = tokenProvider(), !token.isEmpty {
            urlRequest.setValue("Bearer \(token)", forHTTPHeaderField: "Authorization")
        }
        urlRequest.httpBody = try encoder.encode(request)

        let (data, response) = try await session.data(for: urlRequest)
        guard let http = response as? HTTPURLResponse else {
            throw AmapGatewayError.invalidResponse
        }

        if http.statusCode == 404 || http.statusCode == 405 || http.statusCode == 501 {
            let envelope = try await route(for: request)
            return [envelope.route]
        }

        guard (200 ..< 300).contains(http.statusCode) else {
            if let failure = try? decoder.decode(GatewayFailureEnvelope.self, from: data) {
                throw AmapGatewayError.rejected(
                    code: failure.error.code,
                    message: failure.error.message
                )
            }
            throw AmapGatewayError.invalidResponse
        }

        let envelope = try decoder.decode(RouteOptionsEnvelope.self, from: data)
        guard envelope.protocolVersion == 1,
              envelope.requestID == request.requestID
        else {
            throw AmapGatewayError.invalidResponse
        }

        var seen = Set<String>()
        let routes = envelope.routes
            .filter { route in
                route.polyline.count >= 2 &&
                    route.totalDistanceM > 0 &&
                    route.totalDurationS > 0 &&
                    seen.insert(route.routeID).inserted
            }
            .prefix(3)
        guard !routes.isEmpty else {
            throw AmapGatewayError.invalidResponse
        }
        return Array(routes)
    }

    func recordTrip(_ payload: RecordedTripPayload) async {
        let endpoint = baseURL.appending(path: "v1/trips/record")
        guard endpoint.scheme == "https" || endpoint.host == "127.0.0.1" || endpoint.host == "localhost" else {
            return
        }
        var urlRequest = URLRequest(url: endpoint)
        urlRequest.httpMethod = "POST"
        urlRequest.timeoutInterval = 10
        urlRequest.setValue("application/json", forHTTPHeaderField: "Content-Type")
        urlRequest.setValue("application/json", forHTTPHeaderField: "Accept")
        if let token = tokenProvider(), !token.isEmpty {
            urlRequest.setValue("Bearer \(token)", forHTTPHeaderField: "Authorization")
        }
        guard let body = try? encoder.encode(payload) else { return }
        urlRequest.httpBody = body
        _ = try? await session.data(for: urlRequest)
    }
}

struct RecordedTripTrackPoint: Encodable, Sendable {
    let longitudeDeg: Double
    let latitudeDeg: Double
    let speedMps: Double?
    let timestampMs: UInt64

    enum CodingKeys: String, CodingKey {
        case longitudeDeg = "longitude_deg"
        case latitudeDeg = "latitude_deg"
        case speedMps = "speed_mps"
        case timestampMs = "timestamp_ms"
    }
}

struct RecordedTripPayload: Encodable, Sendable {
    let origin: WGS84Point
    let destination: WGS84Point
    let destinationName: String?
    let recommendedRouteID: String?
    let recommendedDurationS: UInt32?
    let actualDurationS: UInt32
    let deviated: Bool
    let startedAtMs: UInt64
    let endedAtMs: UInt64
    let points: [RecordedTripTrackPoint]

    enum CodingKeys: String, CodingKey {
        case origin
        case destination
        case destinationName = "destination_name"
        case recommendedRouteID = "recommended_route_id"
        case recommendedDurationS = "recommended_duration_s"
        case actualDurationS = "actual_duration_s"
        case deviated
        case startedAtMs = "started_at_ms"
        case endedAtMs = "ended_at_ms"
        case points
    }
}

private struct RouteOptionsEnvelope: Decodable {
    let protocolVersion: Int
    let requestID: UInt32
    let routes: [RoutePlan]

    enum CodingKeys: String, CodingKey {
        case protocolVersion = "protocol_version"
        case requestID = "request_id"
        case routes
    }
}

private struct GatewayFailureEnvelope: Decodable {
    let error: GatewayFailure
}

private struct GatewayFailure: Decodable {
    let code: String
    let message: String
}
