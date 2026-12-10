import Foundation
import MotoNavigationCore
import XCTest
@testable import Minimal_GPS

final class AccountGatewayClientTests: XCTestCase {
    private var session: URLSession!

    override func setUp() {
        super.setUp()
        let config = URLSessionConfiguration.ephemeral
        config.protocolClasses = [StubURLProtocol.self]
        session = URLSession(configuration: config)
    }

    override func tearDown() {
        StubURLProtocol.setHandler(nil)
        session = nil
        super.tearDown()
    }

    func testExchangeFetchMeAndFavoritesAttachBearerAndDecode() async throws {
        let baseURL = try XCTUnwrap(URL(string: "https://moto.example.com/"))
        let client = AccountGatewayClient(baseURL: baseURL, session: session)

        StubURLProtocol.setHandler { request in
            let path = request.url?.path ?? ""
            switch (request.httpMethod, path) {
            case ("POST", "/v1/auth/exchange"):
                let json = """
                {"protocol_version":1,"access_token":"tok_abc","expires_at_ms":9999999,"user":{"id":"usr_1","email":"stiven@gmail.com","name":"Stiven"}}
                """
                return (HTTPURLResponse(url: request.url!, statusCode: 200, httpVersion: nil, headerFields: nil)!, Data(json.utf8))
            case ("GET", "/v1/favorites"):
                XCTAssertEqual(request.value(forHTTPHeaderField: "Authorization"), "Bearer tok_abc")
                let json = """
                {"protocol_version":1,"favorites":[{"id":"fav_1","label":"Casa","icon":"home","place_id":"p1","place_name":"Calle 85","address":"Calle 85","city":"Bogotá","district":"Chapinero","display_area":"Bogotá","location":{"coordinate_system":"WGS84","longitude_deg":-74.05,"latitude_deg":4.66},"sort_order":0,"created_at_ms":1,"updated_at_ms":2}]}
                """
                return (HTTPURLResponse(url: request.url!, statusCode: 200, httpVersion: nil, headerFields: nil)!, Data(json.utf8))
            case ("DELETE", "/v1/favorites/fav_1"):
                let json = """
                {"error":{"code":"UNAUTHORIZED","message":"Sesión expirada"}}
                """
                return (HTTPURLResponse(url: request.url!, statusCode: 401, httpVersion: nil, headerFields: nil)!, Data(json.utf8))
            default:
                XCTFail("Unexpected request: \(request.httpMethod ?? "") \(path)")
                throw URLError(.badURL)
            }
        }

        let auth = try await client.exchangeAuthTicket(ticket: "t1", codeVerifier: "v1")
        XCTAssertEqual(auth.accessToken, "tok_abc")
        XCTAssertEqual(auth.user.email, "stiven@gmail.com")

        let favs = try await client.listFavorites(token: auth.accessToken)
        XCTAssertEqual(favs.count, 1)
        XCTAssertEqual(favs[0].label, "Casa")

        do {
            try await client.deleteFavorite(id: "fav_1", token: auth.accessToken)
            XCTFail("Expected unauthorized error")
        } catch let error as AccountGatewayError {
            XCTAssertEqual(error, .unauthorized("Sesión expirada"))
        }
    }
}

private final class StubURLProtocol: URLProtocol {
    private static let lock = NSLock()
    private static var handler: ((URLRequest) throws -> (HTTPURLResponse, Data))?

    static func setHandler(_ newHandler: ((URLRequest) throws -> (HTTPURLResponse, Data))?) {
        lock.withLock { handler = newHandler }
    }

    override class func canInit(with request: URLRequest) -> Bool { true }
    override class func canonicalRequest(for request: URLRequest) -> URLRequest { request }

    override func startLoading() {
        let currentHandler = Self.lock.withLock { Self.handler }
        guard let currentHandler else {
            client?.urlProtocol(self, didFailWithError: URLError(.cancelled))
            return
        }
        do {
            let (response, data) = try currentHandler(request)
            client?.urlProtocol(self, didReceive: response, cacheStoragePolicy: .notAllowed)
            client?.urlProtocol(self, didLoad: data)
            client?.urlProtocolDidFinishLoading(self)
        } catch {
            client?.urlProtocol(self, didFailWithError: error)
        }
    }

    override func stopLoading() {}
}
