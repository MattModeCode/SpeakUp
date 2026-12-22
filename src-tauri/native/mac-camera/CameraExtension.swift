import CoreMediaIO
import CoreVideo
import Foundation
import IOKit.audio
import Security

private let deviceID = UUID(uuidString: "B02ED366-BA13-4BAC-8466-DAB51414921F")!
private let duration = CMTime(value: 1, timescale: 15)
private let width = 1280, height = 720

// Source clients are ordinary camera apps. Only our signed host may feed the sink.
private func isPublisher(_ client: CMIOExtensionClient) -> Bool {
    let identifier = "com.mattmodecode.speakup"
    guard client.signingID == identifier, client.pid > 0,
          let team = Bundle.main.object(forInfoDictionaryKey: "SpeakUpTeamID") as? String,
          team.range(of: "^[A-Z0-9]{10}$", options: .regularExpression) != nil else { return false }
    let rule = "anchor apple generic and identifier \"\(identifier)\" and certificate leaf[subject.OU] = \"\(team)\""
    let attributes = [kSecGuestAttributePid as String: client.pid] as CFDictionary
    var code: SecCode?
    var requirement: SecRequirement?
    guard SecCodeCopyGuestWithAttributes(nil, attributes, [], &code) == errSecSuccess, let code,
          SecRequirementCreateWithString(rule as CFString, [], &requirement) == errSecSuccess,
          let requirement else { return false }
    return SecCodeCheckValidity(code, [], requirement) == errSecSuccess
}

private final class Endpoint: NSObject, CMIOExtensionStreamSource {
    unowned let camera: Camera
    let sink: Bool
    let formats: [CMIOExtensionStreamFormat]
    lazy var stream = CMIOExtensionStream(
        localizedName: sink ? "SpeakUp Publisher" : "SpeakUp Camera",
        streamID: UUID(uuidString: sink ? "A656781A-7A8D-4E19-B0E4-3950C7277ED6" : "BE7B5199-66CC-4C8B-9185-517F0F85D3CD")!,
        direction: sink ? .sink : .source, clockType: .hostTime, source: self)

    init(camera: Camera, sink: Bool) {
        self.camera = camera
        self.sink = sink
        formats = [CMIOExtensionStreamFormat(formatDescription: camera.format,
            maxFrameDuration: duration, minFrameDuration: duration, validFrameDurations: nil)]
    }

    var availableProperties: Set<CMIOExtensionProperty> {
        var properties: Set<CMIOExtensionProperty> = [.streamActiveFormatIndex, .streamFrameDuration]
        if sink { properties.formUnion([.streamSinkBufferQueueSize, .streamSinkBuffersRequiredForStartup]) }
        return properties
    }

    func streamProperties(forProperties properties: Set<CMIOExtensionProperty>) throws -> CMIOExtensionStreamProperties {
        let result = CMIOExtensionStreamProperties(dictionary: [:])
        if properties.contains(.streamActiveFormatIndex) { result.activeFormatIndex = 0 }
        if properties.contains(.streamFrameDuration) { result.frameDuration = duration }
        if properties.contains(.streamSinkBufferQueueSize) { result.sinkBufferQueueSize = 2 }
        if properties.contains(.streamSinkBuffersRequiredForStartup) { result.sinkBuffersRequiredForStartup = 1 }
        return result
    }

    func setStreamProperties(_ properties: CMIOExtensionStreamProperties) throws {}

    func authorizedToStartStream(for client: CMIOExtensionClient) -> Bool {
        if !sink { return true }
        guard camera.publisher == nil, isPublisher(client) else { return false }
        camera.publisher = client
        return true
    }

    func startStream() throws {
        if sink { camera.publishing = true } else { camera.readers += 1 }
        camera.updateTimer()
    }

    func stopStream() throws {
        if sink { return camera.clearPublisher() }
        camera.readers = max(0, camera.readers - 1)
        camera.updateTimer()
    }
}

// All source callbacks and the frame clock run on the provider's serial client queue.
private final class Camera: NSObject, CMIOExtensionDeviceSource {
    lazy var device = CMIOExtensionDevice(localizedName: "SpeakUp Camera",
        deviceID: deviceID, legacyDeviceID: deviceID.uuidString, source: self)
    lazy var source = Endpoint(camera: self, sink: false)
    lazy var sink = Endpoint(camera: self, sink: true)
    let format: CMVideoFormatDescription
    private let black: CVPixelBuffer
    var publisher: CMIOExtensionClient?
    var publishing = false
    var readers = 0
    private var generation: UInt64 = 0
    private var pending = false
    private var latest: CMSampleBuffer?
    private var timer: DispatchSourceTimer?

    init(black: CVPixelBuffer) throws {
        self.black = black
        format = try CMVideoFormatDescription(imageBuffer: black)
        super.init()
        try device.addStream(source.stream)
        try device.addStream(sink.stream)
    }

    var availableProperties: Set<CMIOExtensionProperty> { [.deviceTransportType, .deviceModel] }
    func deviceProperties(forProperties properties: Set<CMIOExtensionProperty>) throws -> CMIOExtensionDeviceProperties {
        let result = CMIOExtensionDeviceProperties(dictionary: [:])
        if properties.contains(.deviceTransportType) { result.transportType = kIOAudioDeviceTransportTypeVirtual }
        if properties.contains(.deviceModel) { result.model = "SpeakUp Camera" }
        return result
    }
    func setDeviceProperties(_ properties: CMIOExtensionDeviceProperties) throws {}

    func clearPublisher() {
        generation &+= 1
        publisher = nil
        publishing = false
        pending = false
        latest = nil
        updateTimer()
    }

    func updateTimer() {
        guard publishing || readers > 0 else {
            timer?.cancel()
            timer = nil
            return
        }
        guard timer == nil else { return }
        let clock = DispatchSource.makeTimerSource(queue: .main)
        clock.schedule(deadline: .now(), repeating: .nanoseconds(1_000_000_000 / 15))
        clock.setEventHandler { [weak self] in self?.tick() }
        timer = clock
        clock.resume()
    }

    private func tick() {
        if publishing, !pending, let publisher {
            pending = true
            sink.stream.consumeSampleBuffer(from: publisher) { [weak self, generation] sample, sequence, _, _, error in
                DispatchQueue.main.async {
                    guard let self, self.generation == generation else { return }
                    self.pending = false
                    guard error == nil, let sample else { return }
                    if let image = sample.imageBuffer, CVPixelBufferGetWidth(image) == width,
                       CVPixelBufferGetHeight(image) == height,
                       CVPixelBufferGetPixelFormatType(image) == kCVPixelFormatType_32BGRA {
                        self.latest = sample
                    }
                    self.sink.stream.notifyScheduledOutputChanged(CMIOExtensionScheduledOutput(
                        sequenceNumber: sequence, hostTimeInNanoseconds: DispatchTime.now().uptimeNanoseconds))
                }
            }
        }
        let now = CMClockGetTime(CMClockGetHostTimeClock())
        if let latest, !(0..<1).contains((now - latest.presentationTimeStamp).seconds) {
            self.latest = nil
        }
        guard readers > 0 else { return }
        var timing = CMSampleTimingInfo(duration: duration, presentationTimeStamp: now, decodeTimeStamp: .invalid)
        var output: CMSampleBuffer?
        guard CMSampleBufferCreateReadyWithImageBuffer(allocator: nil, imageBuffer: latest?.imageBuffer ?? black,
            formatDescription: format, sampleTiming: &timing, sampleBufferOut: &output) == noErr, let output else { return }
        source.stream.send(output, discontinuity: [], hostTimeInNanoseconds: UInt64(now.convertScale(1_000_000_000, method: .default).value))
    }
}

private final class Provider: NSObject, CMIOExtensionProviderSource {
    lazy var provider = CMIOExtensionProvider(source: self, clientQueue: .main)
    let camera: Camera

    init(camera: Camera) throws {
        self.camera = camera
        super.init()
        try provider.addDevice(camera.device)
    }
    func connect(to client: CMIOExtensionClient) throws {}
    func disconnect(from client: CMIOExtensionClient) {
        if client.clientID == camera.publisher?.clientID { camera.clearPublisher() }
    }
    var availableProperties: Set<CMIOExtensionProperty> { [.providerManufacturer] }
    func providerProperties(forProperties properties: Set<CMIOExtensionProperty>) throws -> CMIOExtensionProviderProperties {
        let result = CMIOExtensionProviderProperties(dictionary: [:])
        result.manufacturer = "SpeakUp"
        return result
    }
    func setProviderProperties(_ properties: CMIOExtensionProviderProperties) throws {}
}

private func makeBlackFrame() throws -> CVPixelBuffer {
    var buffer: CVPixelBuffer?
    let attributes = [kCVPixelBufferIOSurfacePropertiesKey: [:]] as CFDictionary
    guard CVPixelBufferCreate(nil, width, height, kCVPixelFormatType_32BGRA, attributes, &buffer) == kCVReturnSuccess,
          let buffer, CVPixelBufferLockBaseAddress(buffer, []) == kCVReturnSuccess else { throw CocoaError(.coderInvalidValue) }
    defer { CVPixelBufferUnlockBaseAddress(buffer, []) }
    guard let pixels = CVPixelBufferGetBaseAddress(buffer) else { throw CocoaError(.coderInvalidValue) }
    pixels.initializeMemory(as: UInt32.self, repeating: 0xff000000, count: CVPixelBufferGetBytesPerRow(buffer) * height / 4)
    return buffer
}

private let service = try Provider(camera: Camera(black: makeBlackFrame()))
CMIOExtensionProvider.startService(provider: service.provider)
CFRunLoopRun()
