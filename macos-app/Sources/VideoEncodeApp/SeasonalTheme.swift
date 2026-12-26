import SwiftUI

/// Shared layout metrics so every rounded surface stays visually consistent.
enum UIMetrics {
    static let cornerRadius: CGFloat = 12
    static let cardStrokeWidth: CGFloat = 0.75
}

/// Computes WCAG relative luminance for an sRGB color in 0...1.
private func relativeLuminance(r: Double, g: Double, b: Double) -> Double {
    func linearize(_ c: Double) -> Double {
        c <= 0.03928 ? c / 12.92 : pow((c + 0.055) / 1.055, 2.4)
    }
    return 0.2126 * linearize(r) + 0.7152 * linearize(g) + 0.0722 * linearize(b)
}

/// Returns high-contrast ink (dark or white) for a given sRGB background.
func contrastingInk(r: Double, g: Double, b: Double) -> Color {
    relativeLuminance(r: r, g: g, b: b) > 0.22
        ? Color(red: 0.05, green: 0.07, blue: 0.10)
        : .white
}

enum SeasonalTheme: String, CaseIterable, Identifiable {
    case spring
    case summer
    case autumn
    case winter
    case halloween
    case christmas
    case easter

    var id: String { rawValue }

    var displayName: String {
        switch self {
        case .spring: return "Spring"
        case .summer: return "Summer"
        case .autumn: return "Autumn"
        case .winter: return "Winter"
        case .halloween: return "Halloween"
        case .christmas: return "Christmas"
        case .easter: return "Easter"
        }
    }

    var editionTitle: String {
        "\(displayName) Edition"
    }

    var symbolName: String {
        switch self {
        case .spring: return "camera.macro"
        case .summer: return "sun.max.fill"
        case .autumn: return "leaf.fill"
        case .winter: return "snowflake"
        case .halloween: return "moon.stars.fill"
        case .christmas: return "sparkles"
        case .easter: return "sun.haze.fill"
        }
    }

    var primaryRGB: (r: Double, g: Double, b: Double) {
        switch self {
        case .spring: return (0.96, 0.56, 0.72)
        case .summer: return (0.18, 0.83, 0.75)
        case .autumn: return (0.97, 0.48, 0.14)
        case .winter: return (0.38, 0.72, 0.99)
        case .halloween: return (1.00, 0.46, 0.10)
        case .christmas: return (0.13, 0.68, 0.45)
        case .easter: return (0.76, 0.56, 0.98)
        }
    }

    var secondaryRGB: (r: Double, g: Double, b: Double) {
        switch self {
        case .spring: return (0.30, 0.85, 0.52)
        case .summer: return (0.98, 0.45, 0.52)
        case .autumn: return (0.86, 0.22, 0.22)
        case .winter: return (0.20, 0.84, 0.90)
        case .halloween: return (0.66, 0.33, 0.97)
        case .christmas: return (0.90, 0.24, 0.31)
        case .easter: return (0.37, 0.91, 0.80)
        }
    }

    var accentRGB: (r: Double, g: Double, b: Double) {
        switch self {
        case .spring: return (0.98, 0.86, 0.34)
        case .summer: return (0.99, 0.75, 0.18)
        case .autumn: return (0.96, 0.68, 0.16)
        case .winter: return (0.76, 0.88, 1.00)
        case .halloween: return (0.58, 0.88, 0.20)
        case .christmas: return (0.96, 0.78, 0.32)
        case .easter: return (0.99, 0.88, 0.46)
        }
    }

    var primary: Color {
        let c = primaryRGB
        return Color(red: c.r, green: c.g, blue: c.b)
    }

    var secondary: Color {
        let c = secondaryRGB
        return Color(red: c.r, green: c.g, blue: c.b)
    }

    var accent: Color {
        let c = accentRGB
        return Color(red: c.r, green: c.g, blue: c.b)
    }

    var onPrimary: Color {
        let c = primaryRGB
        return contrastingInk(r: c.r, g: c.g, b: c.b)
    }

    var onSecondary: Color {
        let c = secondaryRGB
        return contrastingInk(r: c.r, g: c.g, b: c.b)
    }

    var onAccent: Color {
        let c = accentRGB
        return contrastingInk(r: c.r, g: c.g, b: c.b)
    }

    var glow: Color {
        switch self {
        case .spring: return Color(red: 0.49, green: 0.83, blue: 0.99)
        case .summer: return Color(red: 0.22, green: 0.74, blue: 0.97)
        case .autumn: return Color(red: 0.99, green: 0.80, blue: 0.36)
        case .winter: return Color(red: 0.55, green: 0.87, blue: 1.00)
        case .halloween: return Color(red: 0.75, green: 0.52, blue: 0.99)
        case .christmas: return Color(red: 0.55, green: 0.87, blue: 1.00)
        case .easter: return Color(red: 0.98, green: 0.66, blue: 0.83)
        }
    }

    private var bgTopRGB: (r: Double, g: Double, b: Double) {
        switch self {
        case .spring: return (0.05, 0.09, 0.08)
        case .summer: return (0.03, 0.08, 0.13)
        case .autumn: return (0.09, 0.06, 0.04)
        case .winter: return (0.03, 0.06, 0.11)
        case .halloween: return (0.06, 0.03, 0.09)
        case .christmas: return (0.04, 0.09, 0.08)
        case .easter: return (0.07, 0.05, 0.11)
        }
    }

    private var bgBottomRGB: (r: Double, g: Double, b: Double) {
        switch self {
        case .spring: return (0.10, 0.06, 0.09)
        case .summer: return (0.10, 0.06, 0.11)
        case .autumn: return (0.11, 0.05, 0.05)
        case .winter: return (0.06, 0.09, 0.14)
        case .halloween: return (0.10, 0.04, 0.05)
        case .christmas: return (0.09, 0.05, 0.08)
        case .easter: return (0.05, 0.09, 0.09)
        }
    }

    var bgTop: Color {
        let c = bgTopRGB
        return Color(red: c.r, green: c.g, blue: c.b)
    }

    var bgMid: Color {
        let a = bgTopRGB
        let b = bgBottomRGB
        return Color(
            red: (a.r + b.r) * 0.5 + 0.01,
            green: (a.g + b.g) * 0.5 + 0.01,
            blue: (a.b + b.b) * 0.5 + 0.015
        )
    }

    var bgBottom: Color {
        let c = bgBottomRGB
        return Color(red: c.r, green: c.g, blue: c.b)
    }

    /// GPU-composited translucent frosted glass surface fill (avoids CABackdropLayer drag lag).
    var surfaceFill: Color {
        let a = bgTopRGB
        let b = bgBottomRGB
        return Color(
            red: (a.r + b.r) * 0.5 + 0.065,
            green: (a.g + b.g) * 0.5 + 0.070,
            blue: (a.b + b.b) * 0.5 + 0.088
        ).opacity(0.78)
    }

    var sidebarFill: Color {
        let a = bgTopRGB
        return Color(
            red: a.r + 0.025,
            green: a.g + 0.028,
            blue: a.b + 0.040
        ).opacity(0.86)
    }

    var stripColors: [Color] {
        switch self {
        case .spring:
            return [primary, secondary, accent, glow, primary, secondary, accent]
        case .summer:
            return [accent, secondary, primary, glow, accent, secondary, primary]
        case .autumn:
            return [primary, secondary, accent, glow, primary, secondary, accent]
        case .winter:
            return [glow, primary, secondary, accent, glow, primary, secondary]
        case .halloween:
            return [primary, secondary, accent, glow, primary, secondary, accent]
        case .christmas:
            return [secondary, accent, primary, glow, secondary, accent, primary]
        case .easter:
            return [primary, secondary, accent, glow, primary, secondary, accent]
        }
    }

    static func forDate(_ date: Date = Date()) -> SeasonalTheme {
        let calendar = Calendar(identifier: .gregorian)
        let comps = calendar.dateComponents([.year, .month, .day], from: date)
        guard let year = comps.year, let month = comps.month, let day = comps.day else {
            return .winter
        }

        // Holidays take precedence
        if (month == 12 && day >= 1) || (month == 1 && day <= 6) {
            return .christmas
        }
        if (month == 10 && day >= 15) || (month == 11 && day <= 2) {
            return .halloween
        }
        if let easter = westernEasterSunday(year: year, calendar: calendar) {
            let today = calendar.startOfDay(for: date)
            if let start = calendar.date(byAdding: .day, value: -10, to: easter),
               let end = calendar.date(byAdding: .day, value: 3, to: easter),
               today >= start && today <= end {
                return .easter
            }
        }

        // Astronomical/meteorological seasons
        let mmdd = month * 100 + day
        if mmdd >= 320 && mmdd <= 620 {
            return .spring
        } else if mmdd >= 621 && mmdd <= 921 {
            return .summer
        } else if mmdd >= 922 && mmdd <= 1220 {
            return .autumn
        } else {
            return .winter
        }
    }

    /// Anonymous Gregorian algorithm for Western Easter Sunday.
    private static func westernEasterSunday(year: Int, calendar: Calendar) -> Date? {
        let a = year % 19
        let b = year / 100
        let c = year % 100
        let d = b / 4
        let e = b % 4
        let f = (b + 8) / 25
        let g = (b - f + 1) / 3
        let h = (19 * a + b - d - g + 15) % 30
        let i = c / 4
        let k = c % 4
        let l = (32 + 2 * e + 2 * i - h - k) % 7
        let m = (a + 11 * h + 22 * l) / 451
        let month = (h + l - 7 * m + 114) / 31
        let day = ((h + l - 7 * m + 114) % 31) + 1
        return calendar.date(from: DateComponents(year: year, month: month, day: day))
    }
}

/// High-contrast solid seasonal button style with unified corner radius.
struct SeasonalPrimaryButtonStyle: ButtonStyle {
    let fill: Color
    let foreground: Color
    var compact: Bool = false

    @Environment(\.isEnabled) private var isEnabled

    func makeBody(configuration: Configuration) -> some View {
        let effectiveFill = isEnabled ? fill : Color.white.opacity(0.12)
        let effectiveFg = isEnabled ? foreground : Color.white.opacity(0.45)
        configuration.label
            .font(compact ? .caption.weight(.semibold) : .subheadline.weight(.semibold))
            .foregroundStyle(effectiveFg)
            .padding(.horizontal, compact ? 12 : 16)
            .padding(.vertical, compact ? 6 : 10)
            .background(
                RoundedRectangle(cornerRadius: UIMetrics.cornerRadius, style: .continuous)
                    .fill(effectiveFill)
            )
            .opacity(configuration.isPressed ? 0.84 : 1.0)
            .scaleEffect(configuration.isPressed ? 0.99 : 1.0)
            .animation(.easeOut(duration: 0.12), value: configuration.isPressed)
    }
}

/// Lightweight GPU-composited glass card without expensive CABackdropLayer blur passes.
struct LiquidGlassModifier: ViewModifier {
    var padding: CGFloat = 16
    var cornerRadius: CGFloat = UIMetrics.cornerRadius
    var glowColor: Color
    var surfaceColor: Color = Color(red: 0.08, green: 0.10, blue: 0.14).opacity(0.78)
    var borderOpacity: Double = 0.30
    var borderWidth: CGFloat = UIMetrics.cardStrokeWidth

    func body(content: Content) -> some View {
        let shape = RoundedRectangle(cornerRadius: cornerRadius, style: .continuous)
        content
            .padding(padding)
            .background {
                shape
                    .fill(surfaceColor)
                    .overlay {
                        shape.fill(
                            LinearGradient(
                                stops: [
                                    .init(color: Color.white.opacity(0.11), location: 0.0),
                                    .init(color: Color.white.opacity(0.04), location: 0.28),
                                    .init(color: Color.white.opacity(0.01), location: 0.65),
                                    .init(color: glowColor.opacity(0.05), location: 1.0)
                                ],
                                startPoint: .topLeading,
                                endPoint: .bottomTrailing
                            )
                        )
                    }
            }
            .overlay {
                shape.strokeBorder(
                    LinearGradient(
                        colors: [
                            Color.white.opacity(borderOpacity),
                            Color.white.opacity(borderOpacity * 0.30),
                            glowColor.opacity(borderOpacity * 0.65)
                        ],
                        startPoint: .topLeading,
                        endPoint: .bottomTrailing
                    ),
                    lineWidth: borderWidth
                )
            }
            .shadow(color: Color.black.opacity(0.24), radius: 12, x: 0, y: 4)
    }
}

extension View {
    func cardStyle(
        padding: CGFloat = 16,
        cornerRadius: CGFloat = UIMetrics.cornerRadius,
        glowColor: Color,
        surfaceColor: Color = Color(red: 0.08, green: 0.10, blue: 0.14).opacity(0.78),
        borderOpacity: Double = 0.30,
        borderWidth: CGFloat = UIMetrics.cardStrokeWidth
    ) -> some View {
        modifier(
            LiquidGlassModifier(
                padding: padding,
                cornerRadius: cornerRadius,
                glowColor: glowColor,
                surfaceColor: surfaceColor,
                borderOpacity: borderOpacity,
                borderWidth: borderWidth
            )
        )
    }
}

/// Smooth seasonal backdrop using static multi-stop radial gradients and 120fps async particles.
struct SeasonalBackground: View {
    let theme: SeasonalTheme

    var body: some View {
        ZStack {
            // Static multi-stop gradient + smooth radial light pools flattened once on GPU.
            Canvas { context, size in
                let rect = CGRect(origin: .zero, size: size)
                context.fill(
                    Path(rect),
                    with: .linearGradient(
                        Gradient(colors: [theme.bgTop, theme.bgMid, theme.bgBottom]),
                        startPoint: .zero,
                        endPoint: CGPoint(x: size.width, y: size.height)
                    )
                )

                let maxDim = max(size.width, size.height)
                let poolRadius = maxDim * 0.48

                drawLightPool(
                    in: &context,
                    center: CGPoint(x: size.width * 0.16, y: size.height * 0.18),
                    radius: poolRadius,
                    color: theme.primary,
                    peakAlpha: 0.22
                )
                drawLightPool(
                    in: &context,
                    center: CGPoint(x: size.width * 0.86, y: size.height * 0.20),
                    radius: poolRadius * 0.96,
                    color: theme.secondary,
                    peakAlpha: 0.18
                )
                drawLightPool(
                    in: &context,
                    center: CGPoint(x: size.width * 0.54, y: size.height * 0.88),
                    radius: poolRadius * 0.90,
                    color: theme.accent,
                    peakAlpha: 0.13
                )
            }
            .drawingGroup()
            .ignoresSafeArea()

            // Isolated native-refresh-rate (120Hz ProMotion) particle layer.
            SeasonalParticlesLayer(theme: theme)
                .allowsHitTesting(false)
                .ignoresSafeArea()
        }
    }

    private func drawLightPool(
        in context: inout GraphicsContext,
        center: CGPoint,
        radius: CGFloat,
        color: Color,
        peakAlpha: Double
    ) {
        let poolRect = CGRect(
            x: center.x - radius,
            y: center.y - radius,
            width: radius * 2,
            height: radius * 2
        )
        let gradient = Gradient(stops: [
            .init(color: color.opacity(peakAlpha), location: 0.0),
            .init(color: color.opacity(peakAlpha * 0.62), location: 0.30),
            .init(color: color.opacity(peakAlpha * 0.22), location: 0.62),
            .init(color: color.opacity(0.0), location: 1.0)
        ])
        context.fill(
            Path(ellipseIn: poolRect),
            with: .radialGradient(gradient, center: center, startRadius: 0, endRadius: radius)
        )
    }
}

/// Isolated 120fps particle canvas so animation ticks never diff ContentView.
private struct SeasonalParticlesLayer: View {
    let theme: SeasonalTheme

    private struct Particle {
        let xRatio: Double
        let speed: Double
        let size: Double
        let drift: Double
        let phase: Double
        let opacity: Double
        let spin: Double
        let variant: Int
    }

    private static let particles: [Particle] = (0..<42).map { i in
        let seed = Double(i * 97 + 13)
        return Particle(
            xRatio: (seed * 0.6180339887).truncatingRemainder(dividingBy: 1.0),
            speed: 18 + Double(i % 7) * 5,
            size: 2.0 + Double(i % 4) * 1.1,
            drift: 8 + Double(i % 5) * 4,
            phase: Double(i) * 0.7,
            opacity: 0.20 + Double(i % 5) * 0.075,
            spin: (i % 2 == 0 ? 1.0 : -1.0) * (0.6 + Double(i % 5) * 0.22),
            variant: i % 6
        )
    }

    var body: some View {
        TimelineView(.animation) { timeline in
            Canvas(rendersAsynchronously: true) { context, size in
                let t = timeline.date.timeIntervalSinceReferenceDate
                let heightSpan = max(size.height + 28, 120)
                let widthSpan = max(size.width + 30, 100)

                for p in Self.particles {
                    let driftOffset = sin(t * 0.9 + p.phase) * p.drift
                    let angle = t * p.spin + p.phase

                    switch theme {
                    case .spring:
                        let y = (t * p.speed + p.phase * 60).truncatingRemainder(dividingBy: heightSpan) - 14
                        let x = p.xRatio * size.width + driftOffset * 1.35
                        let color: Color = p.variant == 0 ? .white : (p.variant % 2 == 0 ? theme.primary : theme.primary.opacity(0.85))
                        var local = context
                        local.translateBy(x: x, y: y)
                        local.rotate(by: .radians(angle))
                        let rect = CGRect(x: -p.size * 1.15, y: -p.size * 0.65, width: p.size * 2.3, height: p.size * 1.3)
                        local.fill(Path(ellipseIn: rect), with: .color(color.opacity(p.opacity + 0.08)))

                    case .summer:
                        let rawY = (t * (p.speed * 0.65) + p.phase * 70).truncatingRemainder(dividingBy: heightSpan)
                        let y = size.height + 14 - rawY
                        let x = p.xRatio * size.width + driftOffset
                        let pulse = 0.35 + 0.65 * (0.5 + 0.5 * sin(t * 2.6 + p.phase * 2.0))
                        let color = p.variant % 3 == 0 ? theme.primary : theme.accent
                        let r = p.size * 0.9
                        let haloR = r * 2.6
                        let haloRect = CGRect(x: x - haloR, y: y - haloR, width: haloR * 2, height: haloR * 2)
                        context.fill(
                            Path(ellipseIn: haloRect),
                            with: .radialGradient(
                                Gradient(colors: [color.opacity(p.opacity * pulse * 0.65), color.opacity(0)]),
                                center: CGPoint(x: x, y: y),
                                startRadius: 0,
                                endRadius: haloR
                            )
                        )
                        let coreRect = CGRect(x: x - r * 0.7, y: y - r * 0.7, width: r * 1.4, height: r * 1.4)
                        context.fill(Path(ellipseIn: coreRect), with: .color(color.opacity(min(1.0, p.opacity * pulse * 1.4))))

                    case .autumn:
                        let y = (t * (p.speed * 0.92) + p.phase * 64).truncatingRemainder(dividingBy: heightSpan) - 14
                        let baseX = (p.xRatio * size.width + t * 10).truncatingRemainder(dividingBy: widthSpan) - 15
                        let x = baseX + driftOffset * 1.15
                        let color: Color = p.variant % 3 == 0 ? theme.primary : (p.variant % 3 == 1 ? theme.secondary : theme.accent)
                        let s = p.size * 1.35
                        var local = context
                        local.translateBy(x: x, y: y)
                        local.rotate(by: .radians(angle))
                        var leaf = Path()
                        leaf.move(to: CGPoint(x: 0, y: -s))
                        leaf.addQuadCurve(to: CGPoint(x: s * 0.68, y: 0), control: CGPoint(x: s * 0.65, y: -s * 0.55))
                        leaf.addQuadCurve(to: CGPoint(x: 0, y: s), control: CGPoint(x: s * 0.65, y: s * 0.55))
                        leaf.addQuadCurve(to: CGPoint(x: -s * 0.68, y: 0), control: CGPoint(x: -s * 0.65, y: s * 0.55))
                        leaf.addQuadCurve(to: CGPoint(x: 0, y: -s), control: CGPoint(x: -s * 0.65, y: -s * 0.55))
                        leaf.closeSubpath()
                        local.fill(leaf, with: .color(color.opacity(p.opacity + 0.14)))

                    case .winter:
                        let y = (t * p.speed + p.phase * 60).truncatingRemainder(dividingBy: heightSpan) - 14
                        let x = p.xRatio * size.width + driftOffset
                        if p.variant == 0 {
                            let r = p.size * 1.5
                            let twinkle = 0.55 + 0.45 * sin(t * 2.2 + p.phase)
                            let crystalColor = theme.glow.opacity((p.opacity + 0.22) * twinkle)
                            var local = context
                            local.translateBy(x: x, y: y)
                            local.rotate(by: .radians(angle * 0.35))
                            var rays = Path()
                            for ray in 0..<3 {
                                let a = Double(ray) * .pi / 3.0
                                let dx = cos(a) * r
                                let dy = sin(a) * r
                                rays.move(to: CGPoint(x: -dx, y: -dy))
                                rays.addLine(to: CGPoint(x: dx, y: dy))
                            }
                            local.stroke(rays, with: .color(crystalColor), lineWidth: 1.0)
                        } else {
                            let rect = CGRect(x: x, y: y, width: p.size, height: p.size)
                            let color: Color = p.variant % 2 == 0 ? .white : theme.accent
                            context.fill(Path(ellipseIn: rect), with: .color(color.opacity(p.opacity)))
                        }

                    case .halloween:
                        let rawY = (t * (p.speed * 0.78) + p.phase * 68).truncatingRemainder(dividingBy: heightSpan)
                        let y = size.height + 14 - rawY
                        let x = p.xRatio * size.width + driftOffset * 1.1
                        if p.variant == 0 {
                            let w = p.size * 2.4
                            let h = p.size * 0.9
                            let flap = sin(t * 4.5 + p.phase) * h * 0.65
                            var local = context
                            local.translateBy(x: x, y: y)
                            var wings = Path()
                            wings.move(to: CGPoint(x: -w, y: flap))
                            wings.addQuadCurve(to: CGPoint(x: 0, y: 0), control: CGPoint(x: -w * 0.5, y: -h))
                            wings.addQuadCurve(to: CGPoint(x: w, y: flap), control: CGPoint(x: w * 0.5, y: -h))
                            local.stroke(wings, with: .color(theme.secondary.opacity(p.opacity + 0.16)), lineWidth: 1.4)
                        } else {
                            let emberColor: Color = p.variant % 3 == 1 ? theme.primary : (p.variant % 3 == 2 ? theme.secondary : theme.accent)
                            let flicker = 0.5 + 0.5 * sin(t * 3.4 + p.phase * 1.7)
                            let r = p.size * 0.95
                            let haloR = r * 2.4
                            let halo = CGRect(x: x - haloR, y: y - haloR, width: haloR * 2, height: haloR * 2)
                            context.fill(
                                Path(ellipseIn: halo),
                                with: .radialGradient(
                                    Gradient(colors: [emberColor.opacity(p.opacity * flicker * 0.62), emberColor.opacity(0)]),
                                    center: CGPoint(x: x, y: y),
                                    startRadius: 0,
                                    endRadius: haloR
                                )
                            )
                            let core = CGRect(x: x - r * 0.65, y: y - r * 0.65, width: r * 1.3, height: r * 1.3)
                            context.fill(Path(ellipseIn: core), with: .color(emberColor.opacity(min(1.0, p.opacity * 1.2))))
                        }

                    case .christmas:
                        let y = (t * p.speed + p.phase * 60).truncatingRemainder(dividingBy: heightSpan) - 10
                        let x = p.xRatio * size.width + driftOffset
                        if p.variant == 0 {
                            let pulse = 0.45 + 0.55 * sin(t * 2.8 + p.phase)
                            let r = p.size * 1.1
                            let haloR = r * 2.2
                            let halo = CGRect(x: x - haloR, y: y - haloR, width: haloR * 2, height: haloR * 2)
                            context.fill(
                                Path(ellipseIn: halo),
                                with: .radialGradient(
                                    Gradient(colors: [theme.accent.opacity(p.opacity * pulse * 0.68), theme.accent.opacity(0)]),
                                    center: CGPoint(x: x, y: y),
                                    startRadius: 0,
                                    endRadius: haloR
                                )
                            )
                            let core = CGRect(x: x - r * 0.6, y: y - r * 0.6, width: r * 1.2, height: r * 1.2)
                            context.fill(Path(ellipseIn: core), with: .color(theme.accent.opacity(min(1.0, (p.opacity + 0.2) * pulse))))
                        } else {
                            let rect = CGRect(x: x, y: y, width: p.size, height: p.size)
                            context.fill(Path(ellipseIn: rect), with: .color(Color.white.opacity(p.opacity)))
                        }

                    case .easter:
                        let rawY = (t * (p.speed * 0.58) + p.phase * 65).truncatingRemainder(dividingBy: heightSpan)
                        let y = size.height + 14 - rawY
                        let x = p.xRatio * size.width + driftOffset
                        let colors = [theme.primary, theme.secondary, theme.accent, theme.glow]
                        let color = colors[p.variant % colors.count]
                        var local = context
                        local.translateBy(x: x, y: y)
                        local.rotate(by: .radians(angle * 0.7))
                        let rect = CGRect(x: -p.size * 0.72, y: -p.size * 0.98, width: p.size * 1.44, height: p.size * 1.96)
                        local.fill(Path(ellipseIn: rect), with: .color(color.opacity(p.opacity + 0.08)))
                    }
                }
            }
        }
    }
}

/// Smooth 120fps string of 7 pulsing lights drawn in a single async Canvas with radial halos.
struct ThemeAccentStrip: View {
    let theme: SeasonalTheme

    var body: some View {
        let colors = theme.stripColors
        TimelineView(.animation) { timeline in
            Canvas(rendersAsynchronously: true) { context, size in
                let t = timeline.date.timeIntervalSinceReferenceDate
                let spacing: CGFloat = 15
                let cy = size.height * 0.5
                let haloR: CGFloat = 10
                let coreR: CGFloat = 3

                for (idx, color) in colors.enumerated() {
                    let pulse = 0.52 + 0.48 * sin(t * 2.2 + Double(idx) * 0.9)
                    let cx = haloR + CGFloat(idx) * spacing
                    let center = CGPoint(x: cx, y: cy)
                    let haloRect = CGRect(x: cx - haloR, y: cy - haloR, width: haloR * 2, height: haloR * 2)
                    context.fill(
                        Path(ellipseIn: haloRect),
                        with: .radialGradient(
                            Gradient(stops: [
                                .init(color: color.opacity(0.65 * pulse), location: 0.0),
                                .init(color: color.opacity(0.28 * pulse), location: 0.45),
                                .init(color: color.opacity(0.0), location: 1.0)
                            ]),
                            center: center,
                            startRadius: 0,
                            endRadius: haloR
                        )
                    )
                    let coreRect = CGRect(x: cx - coreR, y: cy - coreR, width: coreR * 2, height: coreR * 2)
                    context.fill(Path(ellipseIn: coreRect), with: .color(color.opacity(0.75 + 0.25 * pulse)))
                }
            }
        }
        .frame(width: 112, height: 20)
        .allowsHitTesting(false)
    }
}

/// Borderless tinted badge with unified corner radius and high-contrast light label text.
struct GlassBadge: View {
    let text: String
    let color: Color
    var symbol: String? = nil

    var body: some View {
        HStack(spacing: 6) {
            if let symbol {
                Image(systemName: symbol)
                    .font(.caption2.weight(.semibold))
                    .foregroundStyle(color)
            } else {
                Circle()
                    .fill(color)
                    .frame(width: 7, height: 7)
            }
            Text(text)
                .font(.caption.monospacedDigit().weight(.semibold))
                .foregroundStyle(Color.white.opacity(0.94))
        }
        .padding(.horizontal, 10)
        .padding(.vertical, 5)
        .background(
            RoundedRectangle(cornerRadius: UIMetrics.cornerRadius, style: .continuous)
                .fill(color.opacity(0.20))
        )
    }
}

/// Borderless metric tile with unified corner radius and crisp readability.
struct MetricTile: View {
    let title: String
    let value: String
    let unit: String
    let color: Color

    var body: some View {
        VStack(alignment: .leading, spacing: 4) {
            Text(title)
                .font(.caption)
                .foregroundStyle(Color.white.opacity(0.76))
            Text(value)
                .font(.system(size: 22, weight: .bold, design: .rounded).monospacedDigit())
                .foregroundStyle(color)
                .lineLimit(1)
                .minimumScaleFactor(0.75)
            Text(unit)
                .font(.caption2)
                .foregroundStyle(Color.white.opacity(0.62))
                .lineLimit(1)
        }
        .frame(maxWidth: .infinity, alignment: .leading)
        .padding(12)
        .background(
            RoundedRectangle(cornerRadius: UIMetrics.cornerRadius, style: .continuous)
                .fill(color.opacity(0.14))
        )
    }
}
