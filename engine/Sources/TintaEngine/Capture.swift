import AppKit
import AudioToolbox
import AVFoundation
import CoreAudio
import Foundation
import ObjCCatch

/// Converts host time to seconds on the meeting clock.
enum Clock {
    private static let timebase: mach_timebase_info_data_t = {
        var info = mach_timebase_info_data_t()
        mach_timebase_info(&info)
        return info
    }()

    static func seconds(hostTime: UInt64) -> Double {
        Double(hostTime) * Double(timebase.numer) / Double(timebase.denom) / 1_000_000_000
    }

    static func now() -> UInt64 { mach_absolute_time() }
}

/// Converts any PCM buffer to 16 kHz mono Float32.
final class Resampler {
    private let target = AVAudioFormat(
        commonFormat: .pcmFormatFloat32, sampleRate: Double(ChunkFormat.sampleRate), channels: 1,
        interleaved: false)!
    private var converter: AVAudioConverter?
    private var sourceFormat: AVAudioFormat?

    func convert(_ buffer: AVAudioPCMBuffer) -> [Float] {
        if sourceFormat != buffer.format {
            sourceFormat = buffer.format
            converter = AVAudioConverter(from: buffer.format, to: target)
            // Without this, the converter keeps only the first channel, and a voice on the second channel is lost.
            if buffer.format.channelCount == 2 { converter?.downmix = true }
        }
        guard let converter else { return [] }
        let ratio = target.sampleRate / buffer.format.sampleRate
        let capacity = AVAudioFrameCount(Double(buffer.frameLength) * ratio) + 64
        guard let output = AVAudioPCMBuffer(pcmFormat: target, frameCapacity: capacity) else { return [] }
        var consumed = false
        var error: NSError?
        converter.convert(to: output, error: &error) { _, status in
            if consumed {
                status.pointee = .noDataNow
                return nil
            }
            consumed = true
            status.pointee = .haveData
            return buffer
        }
        if let error {
            Output.shared.log("resample failed: \(error)")
            return []
        }
        guard let data = output.floatChannelData else { return [] }
        return Array(UnsafeBufferPointer(start: data[0], count: Int(output.frameLength)))
    }
}

typealias SampleHandler = (_ samples: [Float], _ hostTime: UInt64) -> Void

// MARK: - Core Audio helpers

enum CoreAudioQuery {
    static func property<T>(_ object: AudioObjectID, _ selector: AudioObjectPropertySelector, _ fallback: T) -> T {
        var address = AudioObjectPropertyAddress(
            mSelector: selector, mScope: kAudioObjectPropertyScopeGlobal, mElement: kAudioObjectPropertyElementMain)
        var size = UInt32(MemoryLayout<T>.size)
        var value = fallback
        let status = withUnsafeMutableBytes(of: &value) {
            AudioObjectGetPropertyData(object, &address, 0, nil, &size, $0.baseAddress!)
        }
        return status == noErr ? value : fallback
    }

    static func string(_ object: AudioObjectID, _ selector: AudioObjectPropertySelector) -> String? {
        var address = AudioObjectPropertyAddress(
            mSelector: selector, mScope: kAudioObjectPropertyScopeGlobal, mElement: kAudioObjectPropertyElementMain)
        var size = UInt32(MemoryLayout<CFString?>.size)
        var value: Unmanaged<CFString>?
        let status = AudioObjectGetPropertyData(object, &address, 0, nil, &size, &value)
        guard status == noErr, let value else { return nil }
        return value.takeRetainedValue() as String
    }

    static func array(_ object: AudioObjectID, _ selector: AudioObjectPropertySelector) -> [AudioObjectID] {
        var address = AudioObjectPropertyAddress(
            mSelector: selector, mScope: kAudioObjectPropertyScopeGlobal, mElement: kAudioObjectPropertyElementMain)
        var size: UInt32 = 0
        guard AudioObjectGetPropertyDataSize(object, &address, 0, nil, &size) == noErr, size > 0 else { return [] }
        var ids = [AudioObjectID](repeating: 0, count: Int(size) / MemoryLayout<AudioObjectID>.size)
        guard AudioObjectGetPropertyData(object, &address, 0, nil, &size, &ids) == noErr else { return [] }
        return ids
    }

    struct AudioProcess {
        let object: AudioObjectID
        let pid: pid_t
        let bundleID: String
        /// The bundle ID of the app that is responsible for the process, when it is a different process.
        /// A web view plays its audio from a WebKit process, which has a WebKit bundle ID.
        let appBundleID: String
        let isRunningInput: Bool
        let isRunningOutput: Bool

        /// True when the bundle ID of the process or of its responsible app starts with the prefix.
        func belongs(to prefix: String) -> Bool {
            bundleID.hasPrefix(prefix) || appBundleID.hasPrefix(prefix)
        }
    }

    static func processes() -> [AudioProcess] {
        array(AudioObjectID(kAudioObjectSystemObject), kAudioHardwarePropertyProcessObjectList).map { object in
            let pid = property(object, kAudioProcessPropertyPID, pid_t(-1))
            return AudioProcess(
                object: object,
                pid: pid,
                bundleID: string(object, kAudioProcessPropertyBundleID) ?? "",
                appBundleID: appBundleID(pid: pid),
                isRunningInput: property(object, kAudioProcessPropertyIsRunningInput, UInt32(0)) != 0,
                isRunningOutput: property(object, kAudioProcessPropertyIsRunningOutput, UInt32(0)) != 0)
        }
    }

    /// `responsibility_get_pid_responsible_for_pid` from libSystem. macOS has no public API for the responsible process.
    private static let responsiblePID: (@convention(c) (pid_t) -> pid_t)? = {
        guard let symbol = dlsym(UnsafeMutableRawPointer(bitPattern: -2), "responsibility_get_pid_responsible_for_pid")
        else { return nil }
        return unsafeBitCast(symbol, to: (@convention(c) (pid_t) -> pid_t).self)
    }()

    private static func appBundleID(pid: pid_t) -> String {
        guard pid > 0, let responsible = responsiblePID?(pid), responsible > 0, responsible != pid else { return "" }
        return NSRunningApplication(processIdentifier: responsible)?.bundleIdentifier ?? ""
    }

    static func defaultOutputDevice() -> AudioObjectID {
        property(
            AudioObjectID(kAudioObjectSystemObject), kAudioHardwarePropertyDefaultOutputDevice,
            AudioObjectID(kAudioObjectUnknown))
    }

    static func defaultOutputUID() -> String? {
        let device = defaultOutputDevice()
        guard device != kAudioObjectUnknown else { return nil }
        return string(device, kAudioDevicePropertyDeviceUID)
    }

    static func nominalSampleRate(of device: AudioObjectID) -> Float64 {
        guard device != kAudioObjectUnknown else { return 0 }
        return property(device, kAudioDevicePropertyNominalSampleRate, Float64(0))
    }

    static func defaultInputDevice() -> AudioObjectID {
        property(
            AudioObjectID(kAudioObjectSystemObject), kAudioHardwarePropertyDefaultInputDevice,
            AudioObjectID(kAudioObjectUnknown))
    }

    static func defaultInputName() -> String? {
        let device = property(
            AudioObjectID(kAudioObjectSystemObject), kAudioHardwarePropertyDefaultInputDevice,
            AudioObjectID(kAudioObjectUnknown))
        guard device != kAudioObjectUnknown else { return nil }
        return string(device, kAudioObjectPropertyName)
    }

    struct InputDevice {
        let id: AudioDeviceID
        let uid: String
        let name: String
        var json: [String: Any] { ["uid": uid, "name": name] }
    }

    /// The devices that can record, such as the built-in microphone, a headset, or an audio interface.
    /// The aggregate devices that voice processing and other apps make for themselves are not in the list.
    static func inputDevices() -> [InputDevice] {
        array(AudioObjectID(kAudioObjectSystemObject), kAudioHardwarePropertyDevices).compactMap { device in
            guard hasInput(device), property(device, kAudioDevicePropertyIsHidden, UInt32(0)) == 0,
                let uid = string(device, kAudioDevicePropertyDeviceUID),
                let name = string(device, kAudioObjectPropertyName),
                !name.hasPrefix("VPAUAggregateAudioDevice"), !name.hasPrefix("CADefaultDeviceAggregate")
            else { return nil }
            return InputDevice(id: device, uid: uid, name: name)
        }
    }

    /// The device with this UID, when it is connected and can record.
    static func inputDevice(uid: String) -> AudioDeviceID? {
        inputDevices().first { $0.uid == uid }?.id
    }

    private static func hasInput(_ device: AudioObjectID) -> Bool {
        var address = AudioObjectPropertyAddress(
            mSelector: kAudioDevicePropertyStreams, mScope: kAudioObjectPropertyScopeInput,
            mElement: kAudioObjectPropertyElementMain)
        var size: UInt32 = 0
        return AudioObjectGetPropertyDataSize(device, &address, 0, nil, &size) == noErr && size > 0
    }
}

// MARK: - Remote audio through a process tap

/// Captures the output of the selected app with a Core Audio process tap.
/// The source is a bundle ID prefix, or "all" for all system audio except this engine.
/// A process matches the prefix by its own bundle ID or by the bundle ID of its responsible app.
/// The capture scans for matching processes every second, because an app creates
/// its audio process only when it plays audio. It also builds a new tap when the default
/// output device or the tap format changes, and when a matching process plays audio but
/// the tap delivers only silence for 2.5 seconds. A device change can leave a tap silent.
final class ProcessTapCapture: @unchecked Sendable {
    private let source: String
    private let handler: SampleHandler
    private let onState: (_ capturing: Bool, _ processes: Int) -> Void
    private let queue = DispatchQueue(label: "tinta.tap")
    /// The IO callback has its own queue. The audio IO thread waits for this queue, so a
    /// teardown on `queue` can stop the device while a callback is due.
    private let ioQueue = DispatchQueue(label: "tinta.tap.io", qos: .userInteractive)
    private let lock = NSLock()
    private var tapID = AudioObjectID(kAudioObjectUnknown)
    private var aggregateID = AudioObjectID(kAudioObjectUnknown)
    private var procID: AudioDeviceIOProcID?
    private var tappedObjects: [AudioObjectID] = []
    private var tappedOutput: String?
    private var tappedFormat: AudioStreamBasicDescription?
    private var tappedRate: Float64 = 0
    /// The last time the tap delivered sound, or the time of the build. `lock` protects it.
    private var lastSound = Date()
    private static let silenceLimit = 2.5
    private var timer: DispatchSourceTimer?
    private let resampler = Resampler()
    private(set) var isCapturing = false

    init(source: String, handler: @escaping SampleHandler, onState: @escaping (Bool, Int) -> Void) {
        self.source = source
        self.handler = handler
        self.onState = onState
    }

    func start() {
        queue.sync { self.refresh() }
        let timer = DispatchSource.makeTimerSource(queue: queue)
        timer.schedule(deadline: .now() + 1, repeating: 1)
        timer.setEventHandler { [weak self] in self?.refresh() }
        timer.resume()
        self.timer = timer
    }

    func stop() {
        timer?.cancel()
        timer = nil
        queue.sync { self.teardown() }
    }

    /// The processes to tap. The engine and this helper do not count.
    private func matchingProcesses() -> [CoreAudioQuery.AudioProcess] {
        let own: Set<pid_t> = [getpid(), getppid()]
        return CoreAudioQuery.processes().filter { !own.contains($0.pid) && (source == "all" || $0.belongs(to: source)) }
            .sorted { $0.object < $1.object }
    }

    private func refresh() {
        let processes = matchingProcesses()
        let objects = source == "all" ? [] : processes.map(\.object)
        if source != "all" && objects.isEmpty {
            if isCapturing { teardown() }
            return
        }
        let output = CoreAudioQuery.defaultOutputUID()
        let device = CoreAudioQuery.defaultOutputDevice()
        let deviceRate = CoreAudioQuery.nominalSampleRate(of: device)
        if isCapturing && objects == tappedObjects && output == tappedOutput && deviceRate == tappedRate {
            lock.lock()
            let silent = Date().timeIntervalSince(lastSound)
            lock.unlock()
            if tapFormat().map({ !Self.sameFormat($0, tappedFormat) }) ?? false {
                Output.shared.log("process tap restarts: the tap format changed")
            } else if silent >= Self.silenceLimit && processes.contains(where: \.isRunningOutput) {
                Output.shared.log("process tap restarts: no sound for \(Int(silent)) seconds while the app plays audio")
            } else {
                return
            }
        }
        teardown()
        do {
            try build(objects: objects)
            tappedObjects = objects
            tappedOutput = output
            tappedRate = deviceRate
            isCapturing = true
            if source != "all" {
                let names = processes.map { $0.appBundleID.isEmpty ? $0.bundleID : "\($0.bundleID) (\($0.appBundleID))" }
                Output.shared.log("process tap: \(names.joined(separator: ", "))")
            }
            onState(true, objects.count)
        } catch {
            Output.shared.log("process tap failed: \(error)")
        }
    }

    private func build(objects: [AudioObjectID]) throws {
        let description: CATapDescription
        if source == "all" {
            let ownObject = CoreAudioQuery.processes().filter { $0.pid == getpid() }.map(\.object)
            description = CATapDescription(stereoGlobalTapButExcludeProcesses: ownObject)
        } else {
            description = CATapDescription(stereoMixdownOfProcesses: objects)
        }
        description.uuid = UUID()
        description.isPrivate = true
        description.muteBehavior = .unmuted
        description.name = "Tinta"

        var tap = AudioObjectID(kAudioObjectUnknown)
        var status = AudioHardwareCreateProcessTap(description, &tap)
        guard status == noErr else { throw EngineError("AudioHardwareCreateProcessTap status \(status)") }
        tapID = tap

        guard let outputUID = CoreAudioQuery.defaultOutputUID() else { throw EngineError("no output device") }
        let aggregate: [String: Any] = [
            kAudioAggregateDeviceNameKey: "Tinta Tap",
            kAudioAggregateDeviceUIDKey: UUID().uuidString,
            kAudioAggregateDeviceMainSubDeviceKey: outputUID,
            kAudioAggregateDeviceIsPrivateKey: true,
            kAudioAggregateDeviceIsStackedKey: false,
            kAudioAggregateDeviceTapAutoStartKey: true,
            kAudioAggregateDeviceSubDeviceListKey: [[kAudioSubDeviceUIDKey: outputUID]],
            kAudioAggregateDeviceTapListKey: [
                [kAudioSubTapDriftCompensationKey: true, kAudioSubTapUIDKey: description.uuid.uuidString]
            ],
        ]
        var device = AudioObjectID(kAudioObjectUnknown)
        status = AudioHardwareCreateAggregateDevice(aggregate as CFDictionary, &device)
        guard status == noErr else { throw EngineError("AudioHardwareCreateAggregateDevice status \(status)") }
        aggregateID = device

        guard var streamDescription = tapFormat() else {
            throw EngineError("no tap format")
        }
        let rate = CoreAudioQuery.nominalSampleRate(of: aggregateID)
        if rate > 0 {
            streamDescription.mSampleRate = rate
        }
        guard let format = AVAudioFormat(streamDescription: &streamDescription) else {
            throw EngineError("cannot create format for rate \(streamDescription.mSampleRate)")
        }
        tappedFormat = streamDescription
        tappedRate = rate
        lock.lock()
        lastSound = Date()
        lock.unlock()

        let handler = self.handler
        let resampler = self.resampler
        status = AudioDeviceCreateIOProcIDWithBlock(&procID, aggregateID, ioQueue) { [weak self] _, input, inputTime, _, _ in
            guard
                let buffer = AVAudioPCMBuffer(pcmFormat: format, bufferListNoCopy: input, deallocator: nil)
            else { return }
            let samples = resampler.convert(buffer)
            if let self, samples.contains(where: { $0 != 0 }) {
                self.lock.lock()
                self.lastSound = Date()
                self.lock.unlock()
            }
            if !samples.isEmpty {
                handler(samples, inputTime.pointee.mHostTime)
            }
        }
        guard status == noErr, let procID else { throw EngineError("IO proc status \(status)") }
        status = AudioDeviceStart(aggregateID, procID)
        guard status == noErr else { throw EngineError("AudioDeviceStart status \(status)") }
    }

    private func tapFormat() -> AudioStreamBasicDescription? {
        guard tapID != kAudioObjectUnknown else { return nil }
        var description = AudioStreamBasicDescription()
        var address = AudioObjectPropertyAddress(
            mSelector: kAudioTapPropertyFormat, mScope: kAudioObjectPropertyScopeGlobal,
            mElement: kAudioObjectPropertyElementMain)
        var size = UInt32(MemoryLayout<AudioStreamBasicDescription>.size)
        return AudioObjectGetPropertyData(tapID, &address, 0, nil, &size, &description) == noErr ? description : nil
    }

    private static func sameFormat(_ a: AudioStreamBasicDescription, _ b: AudioStreamBasicDescription?) -> Bool {
        guard let b else { return false }
        return a.mChannelsPerFrame == b.mChannelsPerFrame
            && a.mFormatID == b.mFormatID && a.mFormatFlags == b.mFormatFlags
    }

    private func teardown() {
        if let procID, aggregateID != kAudioObjectUnknown {
            AudioDeviceStop(aggregateID, procID)
            AudioDeviceDestroyIOProcID(aggregateID, procID)
        }
        procID = nil
        if aggregateID != kAudioObjectUnknown {
            AudioHardwareDestroyAggregateDevice(aggregateID)
            aggregateID = AudioObjectID(kAudioObjectUnknown)
        }
        if tapID != kAudioObjectUnknown {
            AudioHardwareDestroyProcessTap(tapID)
            tapID = AudioObjectID(kAudioObjectUnknown)
        }
        if isCapturing {
            isCapturing = false
            onState(false, 0)
        }
        tappedObjects = []
        tappedOutput = nil
        tappedFormat = nil
        tappedRate = 0
    }
}

// MARK: - Microphone

/// One running microphone source. `MicCapture` stops it before it releases it.
private protocol MicSource: AnyObject {
    func stop()
}

/// How the capture records the microphone of the user.
private enum MicPlan: Equatable {
    /// AVAudioEngine records the default input of macOS. Voice processing can remove echo.
    case defaultInput
    /// An input-only audio unit records this device. AVAudioEngine uses one audio unit for its input and its output,
    /// so it cannot record a device that runs at another sample rate than the output.
    case device(AudioDeviceID)
}

/// Records the default input of macOS with AVAudioEngine. With voice processing, channel 0 carries the processed
/// voice. The other channels carry raw microphone and reference signals, so the source uses channel 0 only.
private final class EngineInput: MicSource {
    private let engine = AVAudioEngine()
    private var observer: NSObjectProtocol?

    init(
        voiceProcessing: Bool, deliver: @escaping (AVAudioPCMBuffer, UInt64, Bool) -> Void,
        onConfigurationChange: @escaping () -> Void
    ) throws {
        let input = engine.inputNode
        if voiceProcessing {
            try input.setVoiceProcessingEnabled(true)
            input.voiceProcessingOtherAudioDuckingConfiguration = AVAudioVoiceProcessingOtherAudioDuckingConfiguration(
                enableAdvancedDucking: false, duckingLevel: .min)
        }
        let format = input.outputFormat(forBus: 0)
        guard format.sampleRate > 0, format.channelCount > 0 else { throw EngineError("microphone unavailable") }
        let firstChannel = voiceProcessing && format.channelCount > 1
        var tapError: NSError?
        let installed = TintaCatchException({
            input.installTap(onBus: 0, bufferSize: 4096, format: format) { buffer, time in
                deliver(buffer, time.isHostTimeValid ? time.hostTime : Clock.now(), firstChannel)
            }
        }, &tapError)
        guard installed else { throw EngineError("cannot record the microphone: \(tapError?.localizedDescription ?? "")") }
        engine.prepare()
        do {
            try engine.start()
        } catch {
            input.removeTap(onBus: 0)
            throw error
        }
        observer = NotificationCenter.default.addObserver(
            forName: .AVAudioEngineConfigurationChange, object: engine, queue: nil
        ) { _ in onConfigurationChange() }
    }

    func stop() {
        if let observer { NotificationCenter.default.removeObserver(observer) }
        observer = nil
        engine.inputNode.removeTap(onBus: 0)
        engine.stop()
    }
}

/// Records one input device with an AUHAL unit that has only its input enabled. The unit uses the format of the
/// device, so any sample rate works. The audio thread copies each buffer and passes it to `queue`.
private final class DeviceInput: MicSource {
    private var unit: AudioUnit?
    private let format: AVAudioFormat
    private let scratch: AVAudioPCMBuffer
    private let deliver: (AVAudioPCMBuffer, UInt64, Bool) -> Void
    private let firstChannel: Bool
    private let queue: DispatchQueue

    init(device: AudioDeviceID, queue: DispatchQueue, deliver: @escaping (AVAudioPCMBuffer, UInt64, Bool) -> Void) throws {
        self.queue = queue
        self.deliver = deliver
        var description = AudioComponentDescription(
            componentType: kAudioUnitType_Output, componentSubType: kAudioUnitSubType_HALOutput,
            componentManufacturer: kAudioUnitManufacturer_Apple, componentFlags: 0, componentFlagsMask: 0)
        guard let component = AudioComponentFindNext(nil, &description) else {
            throw EngineError("the input audio unit is not available")
        }
        var created: AudioUnit?
        try Self.check(AudioComponentInstanceNew(component, &created), "create the input audio unit")
        guard let unit = created else { throw EngineError("cannot create the input audio unit") }
        do {
            var on: UInt32 = 1
            var off: UInt32 = 0
            let flagSize = UInt32(MemoryLayout<UInt32>.size)
            try Self.check(
                AudioUnitSetProperty(unit, kAudioOutputUnitProperty_EnableIO, kAudioUnitScope_Input, 1, &on, flagSize),
                "enable the input")
            try Self.check(
                AudioUnitSetProperty(unit, kAudioOutputUnitProperty_EnableIO, kAudioUnitScope_Output, 0, &off, flagSize),
                "disable the output")
            var device = device
            try Self.check(
                AudioUnitSetProperty(
                    unit, kAudioOutputUnitProperty_CurrentDevice, kAudioUnitScope_Global, 0, &device,
                    UInt32(MemoryLayout<AudioDeviceID>.size)),
                "select the microphone")
            var hardware = AudioStreamBasicDescription()
            var formatSize = UInt32(MemoryLayout<AudioStreamBasicDescription>.size)
            try Self.check(
                AudioUnitGetProperty(unit, kAudioUnitProperty_StreamFormat, kAudioUnitScope_Input, 1, &hardware, &formatSize),
                "read the microphone format")
            guard hardware.mSampleRate > 0, hardware.mChannelsPerFrame > 0,
                let format = AVAudioFormat(
                    commonFormat: .pcmFormatFloat32, sampleRate: hardware.mSampleRate,
                    channels: hardware.mChannelsPerFrame, interleaved: false)
            else { throw EngineError("the microphone has no usable format") }
            var client = format.streamDescription.pointee
            try Self.check(
                AudioUnitSetProperty(unit, kAudioUnitProperty_StreamFormat, kAudioUnitScope_Output, 1, &client, formatSize),
                "set the recording format")
            var maxFrames: UInt32 = 4096
            var maxSize = UInt32(MemoryLayout<UInt32>.size)
            AudioUnitGetProperty(unit, kAudioUnitProperty_MaximumFramesPerSlice, kAudioUnitScope_Global, 0, &maxFrames, &maxSize)
            guard let scratch = AVAudioPCMBuffer(pcmFormat: format, frameCapacity: max(maxFrames, 4096)) else {
                throw EngineError("cannot allocate the microphone buffer")
            }
            self.format = format
            self.scratch = scratch
            // The resampler mixes one or two channels to mono. With more channels, channel 0 carries the voice.
            self.firstChannel = format.channelCount > 2
            self.unit = unit
        } catch {
            AudioComponentInstanceDispose(unit)
            throw error
        }
        var callback = AURenderCallbackStruct(
            inputProc: { refCon, flags, timestamp, _, frames, _ in
                Unmanaged<DeviceInput>.fromOpaque(refCon).takeUnretainedValue().render(flags, timestamp, frames)
            },
            inputProcRefCon: Unmanaged.passUnretained(self).toOpaque())
        do {
            try Self.check(
                AudioUnitSetProperty(
                    unit, kAudioOutputUnitProperty_SetInputCallback, kAudioUnitScope_Global, 0, &callback,
                    UInt32(MemoryLayout<AURenderCallbackStruct>.size)),
                "set the input callback")
            try Self.check(AudioUnitInitialize(unit), "start the input audio unit")
            try Self.check(AudioOutputUnitStart(unit), "start the microphone")
        } catch {
            AudioUnitUninitialize(unit)
            AudioComponentInstanceDispose(unit)
            self.unit = nil
            throw error
        }
    }

    private func render(
        _ flags: UnsafeMutablePointer<AudioUnitRenderActionFlags>, _ timestamp: UnsafePointer<AudioTimeStamp>,
        _ frames: UInt32
    ) -> OSStatus {
        guard let unit, frames <= scratch.frameCapacity else { return noErr }
        scratch.frameLength = frames
        let list = UnsafeMutableAudioBufferListPointer(scratch.mutableAudioBufferList)
        for index in list.indices {
            list[index].mDataByteSize = frames * UInt32(MemoryLayout<Float>.size)
        }
        let status = AudioUnitRender(unit, flags, timestamp, 1, frames, scratch.mutableAudioBufferList)
        guard status == noErr, let copy = AVAudioPCMBuffer(pcmFormat: format, frameCapacity: frames),
            let source = scratch.floatChannelData, let target = copy.floatChannelData
        else { return status }
        copy.frameLength = frames
        for channel in 0..<Int(format.channelCount) {
            target[channel].update(from: source[channel], count: Int(frames))
        }
        let host = timestamp.pointee.mFlags.contains(.hostTimeValid) ? timestamp.pointee.mHostTime : Clock.now()
        let deliver = self.deliver
        let firstChannel = self.firstChannel
        queue.async { deliver(copy, host, firstChannel) }
        return noErr
    }

    deinit { stop() }

    func stop() {
        guard let unit else { return }
        AudioOutputUnitStop(unit)
        AudioUnitUninitialize(unit)
        AudioComponentInstanceDispose(unit)
        self.unit = nil
    }

    private static func check(_ status: OSStatus, _ action: String) throws {
        guard status == noErr else { throw EngineError("cannot \(action) (error \(status))") }
    }
}

/// Captures the microphone of the user. Without a pick, or when the pick is the default input of macOS, AVAudioEngine
/// records the default input, and voice processing removes echo when the sound plays through speakers. With
/// headphones, the capture records the microphone directly, because voice processing there only makes other audio
/// quieter. A picked microphone that is not the default input records through its own audio unit, without echo
/// removal.
///
/// When the user picks another microphone during a recording, the new source starts before the old source stops.
/// The old source delivers audio until the first buffer of the new source arrives, so the recording has no gap.
///
/// The capture starts a new source when the audio hardware changes its configuration (for example when Bluetooth
/// headphones switch to their microphone mode as a call app unmutes), when no audio arrives for 2 seconds, when the
/// sound moves between speakers and headphones, and when the device to record changes (a microphone is connected or
/// disconnected, or the default input changes). A source that fails gives a warning, and the capture records the
/// default input. The engine never stops because of the microphone.
final class MicCapture: @unchecked Sendable {
    private let handler: SampleHandler
    private let resampler = Resampler()
    private let queue = DispatchQueue(label: "tinta.mic")

    /// The UID of the microphone that the user picked, or nil for the default input of macOS. Only `queue` uses it.
    private var deviceUID: String?
    /// The picked UID after its device failed to record. The capture records the default input instead, until the
    /// user picks again or the device is disconnected. Only `queue` uses it.
    private var refusedUID: String?
    private var warnedMissing = false
    private var warnedNoEchoRemoval = false

    /// The source that delivers audio, and its plan and output route. Only `queue` uses them.
    private var current: MicSource?
    private var currentPlan: MicPlan?
    private var route = OutputRoute.speakers
    /// A source that started for a new pick and has not delivered audio yet. Only `queue` uses it.
    private var pending: (source: MicSource, plan: MicPlan, generation: Int, started: Date)?

    /// The generation of the source whose audio goes to the handler. `lock` protects it and `lastBuffer`.
    private let lock = NSLock()
    private var activeGeneration = 0
    private var nextGeneration = 0
    private var lastBuffer = Date()

    private var lastRestart = Date.distantPast
    private var running = false
    private var watchdog: DispatchSourceTimer?
    private static let silenceLimit = 2.0

    init(deviceUID: String?, handler: @escaping SampleHandler) {
        self.deviceUID = deviceUID
        self.handler = handler
    }

    func start() throws {
        try queue.sync {
            try replaceSource()
            running = true
        }
        let timer = DispatchSource.makeTimerSource(queue: queue)
        timer.schedule(deadline: .now() + 1, repeating: 1)
        timer.setEventHandler { [weak self] in self?.checkFlow() }
        timer.resume()
        watchdog = timer
    }

    func stop() {
        watchdog?.cancel()
        watchdog = nil
        queue.sync {
            running = false
            dropPending()
            current?.stop()
            current = nil
            currentPlan = nil
        }
    }

    /// Records another microphone from now on. Nil is the default input of macOS.
    func setDevice(_ uid: String?) {
        queue.async { [self] in
            guard uid != deviceUID else { return }
            deviceUID = uid
            refusedUID = nil
            warnedMissing = false
            guard running else { return }
            let plan = resolvePlan()
            guard plan != currentPlan else {
                // The user picked the recording microphone again before the new one gave audio.
                dropPending()
                return
            }
            Output.shared.log("microphone capture switches: the user picked another microphone")
            switchSource(to: plan)
        }
    }

    // MARK: Sources

    /// The plan for the current pick. Runs on `queue`.
    private func resolvePlan() -> MicPlan {
        guard let deviceUID, deviceUID != refusedUID else { return .defaultInput }
        guard let device = CoreAudioQuery.inputDevice(uid: deviceUID) else {
            if !warnedMissing {
                warnedMissing = true
                Output.shared.event(
                    "warning",
                    ["message": "The microphone you picked is not connected. Tinta records the default microphone until you connect it."])
            }
            return .defaultInput
        }
        warnedMissing = false
        return device == CoreAudioQuery.defaultInputDevice() ? .defaultInput : .device(device)
    }

    /// Starts a source for the plan. A picked device that fails is refused, and the default input records instead.
    /// Runs on `queue`.
    private func makeSource(_ plan: MicPlan, generation: Int) throws -> (MicSource, MicPlan) {
        let deliver: (AVAudioPCMBuffer, UInt64, Bool) -> Void = { [weak self] buffer, host, firstChannel in
            self?.deliver(buffer, host, firstChannel, generation: generation)
        }
        switch plan {
        case .device(let device):
            do {
                let source = try DeviceInput(device: device, queue: queue, deliver: deliver)
                if route == .speakers { warnNoEchoRemoval() }
                return (source, plan)
            } catch {
                Output.shared.log("the picked microphone failed, recording the default microphone: \(error)")
                refusedUID = deviceUID
                Output.shared.event(
                    "warning", ["message": "Tinta cannot record the microphone you picked. Tinta records the default microphone."])
                return try makeSource(.defaultInput, generation: generation)
            }
        case .defaultInput:
            let onChange: () -> Void = { [weak self] in
                self?.queue.async { self?.restart("the audio configuration changed") }
            }
            if route == .speakers {
                do {
                    return (try EngineInput(voiceProcessing: true, deliver: deliver, onConfigurationChange: onChange), plan)
                } catch {
                    Output.shared.log("voice processing failed, recording without echo removal: \(error)")
                }
            }
            let source = try EngineInput(voiceProcessing: false, deliver: deliver, onConfigurationChange: onChange)
            if route == .speakers { warnNoEchoRemoval() }
            return (source, plan)
        }
    }

    /// Stops the current source, then starts a source for the current pick. Runs on `queue`.
    private func replaceSource() throws {
        dropPending()
        current?.stop()
        current = nil
        currentPlan = nil
        route = OutputRoute.current()
        let generation = takeGeneration()
        let (source, plan) = try makeSource(resolvePlan(), generation: generation)
        current = source
        currentPlan = plan
        lock.lock()
        activeGeneration = generation
        lastBuffer = Date()
        lock.unlock()
    }

    /// Starts a source for the plan while the current source still records. The current source stops when the
    /// new source delivers its first buffer. Runs on `queue`.
    private func switchSource(to plan: MicPlan) {
        dropPending()
        lastRestart = Date()
        let generation = takeGeneration()
        do {
            let (source, resolved) = try makeSource(plan, generation: generation)
            if resolved == currentPlan, case .defaultInput = resolved {
                // The pick fell back to the default input, which already records.
                source.stop()
                return
            }
            pending = (source, resolved, generation, Date())
        } catch {
            Output.shared.log("microphone switch failed: \(error)")
            restart("the switch failed")
        }
    }

    /// Promotes the pending source after its first buffer. Runs on `queue`.
    private func promote(_ generation: Int) {
        guard let pending, pending.generation == generation else { return }
        self.pending = nil
        current?.stop()
        current = pending.source
        currentPlan = pending.plan
        Output.shared.log("microphone capture switched")
    }

    private func dropPending() {
        pending?.source.stop()
        pending = nil
    }

    private func takeGeneration() -> Int {
        lock.lock()
        defer { lock.unlock() }
        nextGeneration += 1
        return nextGeneration
    }

    /// Passes the audio of the active source to the handler. The first buffer of the pending source makes it the
    /// active source, so the audio of the old source stops at that point.
    private func deliver(_ buffer: AVAudioPCMBuffer, _ host: UInt64, _ firstChannel: Bool, generation: Int) {
        lock.lock()
        if generation > activeGeneration {
            activeGeneration = generation
            queue.async { [weak self] in self?.promote(generation) }
        }
        let active = generation == activeGeneration
        if active { lastBuffer = Date() }
        lock.unlock()
        guard active else { return }
        var source = buffer
        if firstChannel, let data = buffer.floatChannelData,
            let mono = AVAudioFormat(
                commonFormat: .pcmFormatFloat32, sampleRate: buffer.format.sampleRate, channels: 1, interleaved: false),
            let copy = AVAudioPCMBuffer(pcmFormat: mono, frameCapacity: buffer.frameLength),
            let target = copy.floatChannelData
        {
            copy.frameLength = buffer.frameLength
            target[0].update(from: data[0], count: Int(buffer.frameLength))
            source = copy
        }
        // The engine tap and the device queue can both call this during a switch. The lock keeps the resampler
        // and the order of the audio safe.
        lock.lock()
        let samples = resampler.convert(source)
        lock.unlock()
        if !samples.isEmpty { handler(samples, host) }
    }

    private func warnNoEchoRemoval() {
        guard !warnedNoEchoRemoval else { return }
        warnedNoEchoRemoval = true
        Output.shared.event(
            "warning", ["message": "Echo removal is not available with this microphone. Use headphones to avoid echo."])
    }

    // MARK: Watchdog

    /// Stops the sources and starts a new one. Runs on `queue`.
    private func restart(_ reason: String) {
        guard running, Date().timeIntervalSince(lastRestart) >= Self.silenceLimit else { return }
        lastRestart = Date()
        Output.shared.log("microphone capture restarts: \(reason)")
        do {
            try replaceSource()
        } catch {
            Output.shared.log("microphone restart failed: \(error)")
        }
    }

    private func checkFlow() {
        guard running else { return }
        if let pending, Date().timeIntervalSince(pending.started) >= Self.silenceLimit {
            Output.shared.log("the new microphone gave no audio, keeping the current microphone")
            dropPending()
            if case .device = pending.plan {
                refusedUID = deviceUID
                Output.shared.event(
                    "warning", ["message": "Tinta cannot record the microphone you picked. Tinta records the default microphone."])
                if case .device = currentPlan { restart("the picked microphone gives no audio") }
            }
            return
        }
        if let refusedUID, CoreAudioQuery.inputDevice(uid: refusedUID) == nil {
            self.refusedUID = nil
        }
        lock.lock()
        let silent = Date().timeIntervalSince(lastBuffer)
        lock.unlock()
        if silent >= Self.silenceLimit {
            restart("no audio for \(Int(silent)) seconds")
        } else if OutputRoute.current() != route {
            restart("the sound moved to \(OutputRoute.current().rawValue)")
        } else if pending == nil, Date().timeIntervalSince(lastRestart) >= Self.silenceLimit {
            let plan = resolvePlan()
            guard plan != currentPlan else { return }
            Output.shared.log("microphone capture switches: the microphone to record changed")
            switchSource(to: plan)
        }
    }
}
