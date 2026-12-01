import AppKit

enum Logo {
    static let box: CGFloat = 1024
    static let smallGrowth: CGFloat = 8

    static func path(svg: String, grow: CGFloat = 0) -> CGPath? {
        let path = CGMutablePath()
        for tag in svg.components(separatedBy: "<circle").dropFirst() {
            guard let x = number(tag, "cx"), let y = number(tag, "cy"), let dot = number(tag, "r") else { continue }
            let r = dot + grow
            path.addEllipse(in: CGRect(x: x - r, y: y - r, width: 2 * r, height: 2 * r))
        }
        return path.isEmpty ? nil : path
    }

    private static func number(_ tag: String, _ name: String) -> CGFloat? {
        guard let start = tag.range(of: " \(name)=\""),
              let end = tag[start.upperBound...].firstIndex(of: "\"")
        else { return nil }
        return Double(tag[start.upperBound..<end]).map { CGFloat($0) }
    }

    static func draw(_ path: CGPath, in rect: CGRect, context: CGContext) {
        let bounds = path.boundingBoxOfPath
        let scale = min(rect.width / bounds.width, rect.height / bounds.height)
        context.saveGState()
        context.translateBy(
            x: rect.midX - bounds.midX * scale,
            y: rect.midY - bounds.midY * scale
        )
        context.scaleBy(x: scale, y: scale)
        context.addPath(path)
        context.fillPath()
        context.restoreGState()
    }
}
