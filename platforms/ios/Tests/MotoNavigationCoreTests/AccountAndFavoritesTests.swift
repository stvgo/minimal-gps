import Foundation
import XCTest
@testable import MotoNavigationCore

final class AccountAndFavoritesTests: XCTestCase {
    func testPKCEChallengeMatchesRFC7636Vector() {
        let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"
        let expected = "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        XCTAssertEqual(AuthPKCEHelper.codeChallengeS256(for: verifier), expected)

        let generated = AuthPKCEHelper.generateCodeVerifier()
        XCTAssertEqual(generated.count, 43)
        XCTAssertFalse(generated.contains("="))
        XCTAssertFalse(generated.contains("+"))
        XCTAssertFalse(generated.contains("/"))
    }

    func testBuildGoogleStartURLAndParseCallbackURL() throws {
        let baseURL = try XCTUnwrap(URL(string: "https://moto.example.com/"))
        let startURL = try XCTUnwrap(
            AuthPKCEHelper.buildGoogleStartURL(gatewayBaseURL: baseURL, codeChallenge: "abc123")
        )
        let components = try XCTUnwrap(URLComponents(url: startURL, resolvingAgainstBaseURL: false))
        XCTAssertEqual(components.path, "/v1/auth/google/start")
        let query = Dictionary(
            uniqueKeysWithValues: (components.queryItems ?? []).compactMap { item in
                item.value.map { (item.name, $0) }
            }
        )
        XCTAssertEqual(query["app_redirect"], "motogps://auth/callback")
        XCTAssertEqual(query["code_challenge"], "abc123")
        XCTAssertEqual(query["code_challenge_method"], "S256")
        XCTAssertEqual(query["platform"], "ios")

        let ticketURL = try XCTUnwrap(URL(string: "motogps://auth/callback?ticket=tkt_999"))
        XCTAssertEqual(AuthPKCEHelper.parseCallbackURL(ticketURL), .ticket("tkt_999"))

        let errorURL = try XCTUnwrap(URL(string: "motogps://auth/callback?error=cancelled"))
        XCTAssertEqual(AuthPKCEHelper.parseCallbackURL(errorURL), .failure("cancelled"))

        let foreignURL = try XCTUnwrap(URL(string: "https://evil.example.com/callback?ticket=bad"))
        XCTAssertEqual(AuthPKCEHelper.parseCallbackURL(foreignURL), .ignored)
    }

    func testFavoriteAddressCodableRoundTrip() throws {
        let json = """
        {
          "protocol_version": 1,
          "favorites": [
            {
              "id": "fav_1",
              "label": "Casa",
              "icon": "home",
              "place_id": "ChIJ1",
              "place_name": "Calle 85",
              "address": "Calle 85 # 11-20",
              "city": "Bogotá",
              "district": "Chapinero",
              "display_area": "Bogotá · Chapinero",
              "location": {
                "coordinate_system": "WGS84",
                "longitude_deg": -74.0528,
                "latitude_deg": 4.6667
              },
              "sort_order": 0,
              "created_at_ms": 1000,
              "updated_at_ms": 2000
            }
          ]
        }
        """
        let envelope = try JSONDecoder().decode(FavoritesListEnvelope.self, from: Data(json.utf8))
        XCTAssertEqual(envelope.favorites.count, 1)
        let fav = envelope.favorites[0]
        XCTAssertEqual(fav.label, "Casa")
        XCTAssertEqual(fav.icon, "home")
        XCTAssertEqual(fav.location.longitudeDeg, -74.0528, accuracy: 1e-6)
    }
}
