import Foundation
import MotoNavigationCore

/// Executes platform effects around the authoritative shared C++ NavApp/NavCore.
/// It contains no route matching, maneuver progression, reroute or traffic policy.
@MainActor
final class SharedNavigationRuntime {
    var onSnapshot: ((MotoNavCoreSnapshot) -> Void)?
    var onFailure: ((String) -> Void)?
    var onTripCompleted: ((RecordedTripPayload) -> Void)?

    private let bridge = MotoNavCoreBridge()
    private let locationSource: any NavigationLocationSource
    private let routeProvider: any NavigationRouteProviding
    private var networkTasks: [UInt32: Task<Void, Never>] = [:]
    private var tickTask: Task<Void, Never>?
    private var activeRoute: ActiveRoute?
    private var destinationPOIID: String?
    private var tripDestination: WGS84Point?
    private var tripDestinationName: String?
    private var tripStartedAtMs: UInt64 = 0
    private var initialRecommendedRouteID: String?
    private var initialRecommendedDurationS: UInt32?
    private var didDeviateDuringTrip = false
    private var didEmitCompletedTrip = false
    private var recordedPoints: [RecordedTripTrackPoint] = []
    private var traveledDistanceM: Double = 0

    /// The accepted route may change after a reroute. Offline downloads must
    /// follow this geometry instead of the original route-preview candidate.
    var activeRoutePolyline: [GCJ02Point] { activeRoute?.plan.polyline ?? [] }

    private struct ActiveRoute {
        let plan: RoutePlan
        let origin: WGS84Point
        let destination: WGS84Point
        let destinationPOIID: String?
    }

    init(
        locationSource: any NavigationLocationSource,
        routeProvider: any NavigationRouteProviding
    ) {
        self.locationSource = locationSource
        self.routeProvider = routeProvider
    }

    @discardableResult
    func start(
        destination: WGS84Point,
        destinationPOIID: String? = nil,
        destinationName: String? = nil
    ) -> Bool {
        stop()
        self.destinationPOIID = destinationPOIID
        tripDestination = destination
        tripDestinationName = destinationName
        tripStartedAtMs = Self.nowMs()
        initialRecommendedRouteID = nil
        initialRecommendedDurationS = nil
        didDeviateDuringTrip = false
        didEmitCompletedTrip = false
        recordedPoints.removeAll(keepingCapacity: true)
        traveledDistanceM = 0
        publish(bridge.reset())
        publish(bridge.setNetworkStateName("online"))
        publish(
            bridge.beginNavigation(
                toLongitude: destination.longitudeDeg,
                latitude: destination.latitudeDeg
            )
        )

        do {
            try locationSource.start(
                onFix: { [weak self] fix in self?.accept(fix) },
                onFailure: { [weak self] message in self?.onFailure?(message) }
            )
        } catch {
            onFailure?(error.localizedDescription)
            self.destinationPOIID = nil
            publish(bridge.cancelNavigation())
            return false
        }

        tickTask = Task { @MainActor [weak self] in
            while !Task.isCancelled {
                try? await Task.sleep(for: .seconds(1))
                guard !Task.isCancelled, let self else { return }
                self.publish(self.bridge.tick(atMs: Self.nowMs()))
            }
        }
        return true
    }

    func stop() {
        emitTripIfEligible()
        locationSource.stop()
        tickTask?.cancel()
        tickTask = nil
        networkTasks.values.forEach { $0.cancel() }
        networkTasks.removeAll()
        activeRoute = nil
        destinationPOIID = nil
        tripDestination = nil
        tripDestinationName = nil
        recordedPoints.removeAll(keepingCapacity: false)
        publish(bridge.cancelNavigation())
    }

    /// Commits an ESP32 page selection through the same shared NavCore that
    /// produces subsequent BLE snapshots, so the phone cannot switch it back.
    @discardableResult
    func selectDisplayPage(rawValue: UInt8) -> Bool {
        let name: String
        switch rawValue {
        case 0: name = "navigation"
        case 1: name = "speed"
        case 2: name = "compass"
        case 3: name = "music"
        case 4: name = "device"
        default: return false
        }
        publish(bridge.selectDisplayPageName(name))
        return bridge.snapshot.displayPageName == name
    }

    private func accept(_ fix: NavigationFix) {
        recordFixForLearning(fix)
        let commands = bridge.pushFixLongitude(
            fix.coordinate.longitudeDeg,
            latitude: fix.coordinate.latitudeDeg,
            accuracyM: fix.horizontalAccuracyM,
            speedMPS: fix.speedMps ?? 0,
            headingDeg: fix.courseDeg ?? .nan,
            timestampMs: UInt64(max(0, fix.timestamp.timeIntervalSince1970 * 1_000))
        )
        publish(commands)
    }

    private func publish(_ commands: [MotoNavCoreCommand]) {
        onSnapshot?(bridge.snapshot)
        if bridge.snapshot.stateName == "arrived" {
            emitTripIfEligible()
        }
        execute(commands)
    }

    private func execute(_ commands: [MotoNavCoreCommand]) {
        for command in commands {
            guard networkTasks[command.requestID] == nil else { continue }
            switch command.typeName {
            case "request_route":
                if command.reroute {
                    didDeviateDuringTrip = true
                }
                let request = RouteRequest(
                    requestID: command.requestID,
                    origin: WGS84Point(
                        longitudeDeg: command.originLongitudeDeg,
                        latitudeDeg: command.originLatitudeDeg
                    ),
                    destination: WGS84Point(
                        longitudeDeg: command.destinationLongitudeDeg,
                        latitudeDeg: command.destinationLatitudeDeg
                    ),
                    isReroute: command.reroute,
                    previousRouteID: bridge.snapshot.routeID.isEmpty
                        ? nil
                        : bridge.snapshot.routeID,
                    destinationPOIID: destinationPOIID
                )
                runRouteRequest(request)

            case "request_traffic":
                // A traffic segment offset is measured from the beginning of
                // the complete route. Refresh with that route's original
                // endpoints, never with the rider's current position.
                guard let activeRoute,
                      activeRoute.plan.routeID == command.routeID
                else {
                    publish(
                        bridge.rejectTrafficRequestID(
                            command.requestID,
                            receivedAtMs: Self.nowMs()
                        )
                    )
                    continue
                }
                let request = RouteRequest(
                    requestID: command.requestID,
                    origin: activeRoute.origin,
                    destination: activeRoute.destination,
                    previousRouteID: activeRoute.plan.routeID,
                    destinationPOIID: activeRoute.destinationPOIID
                )
                runTrafficRequest(request, baseline: activeRoute)

            default:
                continue
            }
        }
    }

    private func runRouteRequest(_ request: RouteRequest) {
        networkTasks[request.requestID] = Task { @MainActor [weak self, routeProvider] in
            defer { self?.networkTasks[request.requestID] = nil }
            do {
                let envelope = try await routeProvider.route(for: request)
                guard !Task.isCancelled, envelope.requestID == request.requestID else { return }
                guard let self else { return }
                let previousGeneration = self.bridge.snapshot.routeGeneration
                let commands = self.bridge.acceptRoute(
                    Self.bridgeRoute(envelope.route),
                    requestID: request.requestID,
                    receivedAtMs: Self.nowMs()
                )
                if self.bridge.snapshot.routeGeneration != previousGeneration,
                   self.bridge.snapshot.routeID == envelope.route.routeID
                {
                    if self.initialRecommendedRouteID == nil {
                        self.initialRecommendedRouteID = envelope.route.routeID
                        self.initialRecommendedDurationS = UInt32(clamping: envelope.route.totalDurationS)
                    }
                    self.activeRoute = ActiveRoute(
                        plan: envelope.route,
                        origin: request.origin,
                        destination: request.destination,
                        destinationPOIID: request.destinationPOIID
                    )
                }
                self.publish(commands)
            } catch is CancellationError {
                return
            } catch {
                guard !Task.isCancelled else { return }
                self?.publish(
                    self?.bridge.rejectRouteRequestID(
                        request.requestID,
                        retryable: true,
                        receivedAtMs: Self.nowMs()
                    ) ?? []
                )
                self?.onFailure?(error.localizedDescription)
            }
        }
    }

    private func runTrafficRequest(_ request: RouteRequest, baseline: ActiveRoute) {
        networkTasks[request.requestID] = Task { @MainActor [weak self, routeProvider] in
            defer { self?.networkTasks[request.requestID] = nil }
            do {
                let envelope = try await routeProvider.route(for: request)
                guard !Task.isCancelled,
                      envelope.requestID == request.requestID,
                      let self
                else { return }

                // AMap can choose a different route during a refresh. Its
                // traffic offsets are unsafe for the currently displayed route
                // unless the complete GCJ-02 polyline still matches exactly.
                guard self.activeRoute?.plan.routeID == baseline.plan.routeID,
                      TrafficRefreshPolicy.sharesCompleteRouteBaseline(
                          current: baseline.plan,
                          refreshed: envelope.route
                      )
                else {
                    self.publish(
                        self.bridge.rejectTrafficRequestID(
                            request.requestID,
                            receivedAtMs: Self.nowMs()
                        )
                    )
                    return
                }

                let snapshot = self.bridge.snapshot
                let remainingDurationS = TrafficRefreshPolicy.remainingDurationSeconds(
                    refreshedCompleteDurationS: envelope.route.totalDurationS,
                    remainingDistanceM: snapshot.remainingDistanceM,
                    completeDistanceM: snapshot.totalDistanceM
                )
                self.publish(
                    self.bridge.acceptTraffic(
                        forRouteID: baseline.plan.routeID,
                        segments: Self.bridgeTraffic(envelope.route.traffic),
                        remainingDurationS: remainingDurationS,
                        requestID: request.requestID,
                        observedAtMs: Self.nowMs()
                    )
                )
            } catch is CancellationError {
                return
            } catch {
                guard !Task.isCancelled else { return }
                self?.publish(
                    self?.bridge.rejectTrafficRequestID(
                        request.requestID,
                        receivedAtMs: Self.nowMs()
                    ) ?? []
                )
            }
        }
    }

    private static func bridgeRoute(_ route: RoutePlan) -> MotoNavRouteValue {
        let value = MotoNavRouteValue()
        value.routeID = route.routeID
        value.totalDistanceM = route.totalDistanceM
        value.totalDurationS = UInt32(clamping: route.totalDurationS)
        value.generatedAtMs = route.generatedAtMs
        value.polyline = route.polyline.map { point in
            let result = MotoNavPointValue()
            result.longitudeDeg = point.longitudeDeg
            result.latitudeDeg = point.latitudeDeg
            return result
        }
        value.maneuvers = route.maneuvers.map { maneuver in
            let result = MotoNavManeuverValue()
            result.identifier = maneuver.id
            result.typeName = maneuver.type.rawValue
            result.routeOffsetM = maneuver.routeOffsetM
            result.roadName = maneuver.roadName
            result.instructionText = maneuver.instruction
            result.roundaboutExit = UInt8(clamping: maneuver.roundaboutExit)
            return result
        }
        value.traffic = bridgeTraffic(route.traffic)
        return value
    }

    private static func bridgeTraffic(_ traffic: [TrafficSegment]) -> [MotoNavTrafficValue] {
        traffic.map { segment in
            let result = MotoNavTrafficValue()
            result.startOffsetM = segment.startOffsetM
            result.endOffsetM = segment.endOffsetM
            result.levelName = segment.level.rawValue
            return result
        }
    }

    private static func nowMs() -> UInt64 {
        UInt64(Date().timeIntervalSince1970 * 1_000)
    }

    private func recordFixForLearning(_ fix: NavigationFix) {
        guard onTripCompleted != nil,
              fix.coordinate.isValid,
              fix.horizontalAccuracyM <= 60,
              recordedPoints.count < 1_500
        else { return }

        let tsMs = UInt64(max(0, fix.timestamp.timeIntervalSince1970 * 1_000))
        if let last = recordedPoints.last {
            let dist = Self.haversineM(
                lat1: last.latitudeDeg,
                lon1: last.longitudeDeg,
                lat2: fix.coordinate.latitudeDeg,
                lon2: fix.coordinate.longitudeDeg
            )
            let dt = tsMs >= last.timestampMs ? tsMs - last.timestampMs : 0
            if dist < 20 && dt < 5_000 {
                return
            }
            traveledDistanceM += dist
        }

        recordedPoints.append(
            RecordedTripTrackPoint(
                longitudeDeg: fix.coordinate.longitudeDeg,
                latitudeDeg: fix.coordinate.latitudeDeg,
                speedMps: fix.speedMps,
                timestampMs: tsMs
            )
        )
    }

    private func emitTripIfEligible() {
        guard !didEmitCompletedTrip,
              let callback = onTripCompleted,
              let destination = tripDestination,
              recordedPoints.count >= 5,
              traveledDistanceM >= 120,
              let first = recordedPoints.first,
              let last = recordedPoints.last
        else { return }

        didEmitCompletedTrip = true
        let endedMs = max(last.timestampMs, Self.nowMs())
        let startedMs = tripStartedAtMs > 0 ? tripStartedAtMs : first.timestampMs
        let durationS = UInt32(clamping: max(1, (endedMs >= startedMs ? endedMs - startedMs : 0) / 1_000))
        let payload = RecordedTripPayload(
            origin: WGS84Point(longitudeDeg: first.longitudeDeg, latitudeDeg: first.latitudeDeg),
            destination: destination,
            destinationName: tripDestinationName,
            recommendedRouteID: initialRecommendedRouteID,
            recommendedDurationS: initialRecommendedDurationS,
            actualDurationS: durationS,
            deviated: didDeviateDuringTrip,
            startedAtMs: startedMs,
            endedAtMs: endedMs,
            points: recordedPoints
        )
        callback(payload)
    }

    private static func haversineM(lat1: Double, lon1: Double, lat2: Double, lon2: Double) -> Double {
        let r = 6_371_000.0
        let dLat = (lat2 - lat1) * .pi / 180
        let dLon = (lon2 - lon1) * .pi / 180
        let a = sin(dLat / 2) * sin(dLat / 2)
            + cos(lat1 * .pi / 180) * cos(lat2 * .pi / 180) * sin(dLon / 2) * sin(dLon / 2)
        return 2 * r * asin(sqrt(min(1, max(0, a))))
    }
}
