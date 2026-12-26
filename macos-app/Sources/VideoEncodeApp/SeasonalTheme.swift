import SwiftUI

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

    var isHoliday: Bool {
        switch self {
        case .halloween, .christmas, .easter:
            return true
        case .spring, .summer, .autumn, .winter:
            return false
        }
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

    var primary: Color {
        switch self {
        case .spring: return Color(red: 0.96, green: 0.56, blue: 0.72)
        case .summer: return Color(red: 0.18, green: 0.83, blue: 0.75)
        case .autumn: return Color(red: 0.97, green: 0.48, blue: 0.14)
        case .winter: return Color(red: 0.38, green: 0.72, blue: 0.99)
        case .halloween: return Color(red: 1.00, green: 0.46, blue: 0.10)
        case .christmas: return Color(red: 0.13, green: 0.68, blue: 0.45)
        case .easter: return Color(red: 0.76, green: 0.56, blue: 0.98)
        }
    }

    var secondary: Color {
        switch self {
        case .spring: return Color(red: 0.30, green: 0.85, blue: 0.52)
        case .summer: return Color(red: 0.98, green: 0.45, blue: 0.52)
        case .autumn: return Color(red: 0.86, green: 0.22, blue: 0.22)
        case .winter: return Color(red: 0.20, green: 0.84, blue: 0.90)
        case .halloween: return Color(red: 0.66, green: 0.33, blue: 0.97)
        case .christmas: return Color(red: 0.90, green: 0.24, blue: 0.31)
        case .easter: return Color(red: 0.37, green: 0.91, blue: 0.80)
        }
    }

    var accent: Color {
        switch self {
        case .spring: return Color(red: 0.98, green: 0.86, blue: 0.34)
        case .summer: return Color(red: 0.99, green: 0.75, blue: 0.18)
        case .autumn: return Color(red: 0.96, green: 0.68, blue: 0.16)
        case .winter: return Color(red: 0.76, green: 0.88, blue: 1.00)
        case .halloween: return Color(red: 0.58, green: 0.88, blue: 0.20)
        case .christmas: return Color(red: 0.96, green: 0.78, blue: 0.32)
        case .easter: return Color(red: 0.99, green: 0.88, blue: 0.46)
        }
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

    var bgTop: Color {
        switch self {
        case .spring: return Color(red: 0.05, green: 0.09, blue: 0.08)
        case .summer: return Color(red: 0.03, green: 0.08, blue: 0.13)
        case .autumn: return Color(red: 0.09, green: 0.06, blue: 0.04)
        case .winter: return Color(red: 0.03, green: 0.06, blue: 0.11)
        case .halloween: return Color(red: 0.06, green: 0.03, blue: 0.09)
        case .christmas: return Color(red: 0.04, green: 0.09, blue: 0.08)
        case .easter: return Color(red: 0.07, green: 0.05, blue: 0.11)
        }
    }

    var bgBottom: Color {
        switch self {
        case .spring: return Color(red: 0.10, green: 0.06, blue: 0.09)
        case .summer: return Color(red: 0.10, green: 0.06, blue: 0.11)
        case .autumn: return Color(red: 0.11, green: 0.05, blue: 0.05)
        case .winter: return Color(red: 0.06, green: 0.09, blue: 0.14)
        case .halloween: return Color(red: 0.10, green: 0.04, blue: 0.05)
        case .christmas: return Color(red: 0.09, green: 0.05, blue: 0.08)
        case .easter: return Color(red: 0.05, green: 0.09, blue: 0.09)
        }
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

    static var seasons: [SeasonalTheme] { [.spring, .summer, .autumn, .winter] }
    static var holidays: [SeasonalTheme] { [.halloween, .christmas, .easter] }

    static func forDate(_ date: Date = Date()) -> SeasonalTheme {
        let calendar = Calendar(identifier: .gregorian)
        let comps = calendar.dateComponents([.year, .month, .day], from: date)
        guard let year = comps.year, let month = comps.month, let day = comps.day else {
            return .winter
        }

        // Holidays first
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

enum ThemeSelection: String, CaseIterable, Identifiable {
    case auto
    case spring
    case summer
    case autumn
    case winter
    case halloween
    case christmas
    case easter

    var id: String { rawValue }

    var resolvedTheme: SeasonalTheme {
        switch self {
        case .auto: return SeasonalTheme.forDate()
        case .spring: return .spring
        case .summer: return .summer
        case .autumn: return .autumn
        case .winter: return .winter
        case .halloween: return .halloween
        case .christmas: return .christmas
        case .easter: return .easter
        }
    }
}

/// Frosted Liquid Glass card with specular rim highlight and subtle ambient glow.
struct LiquidGlassModifier: ViewModifier {
    var padding: CGFloat = 16
    var cornerRadius: CGFloat = 14
    var glowColor: Color

    func body(content: Content) -> some View {
        content
            .padding(padding)
            .background {
                ZStack {
                    RoundedRectangle(cornerRadius: cornerRadius, style: .continuous)
                        .fill(.ultraThinMaterial)
                    RoundedRectangle(cornerRadius: cornerRadius, style: .continuous)
                        .fill(
                            LinearGradient(
                                colors: [
                                    Color.white.opacity(0.11),
                                    Color.white.opacity(0.02),
                                    glowColor.opacity(0.04)
                                ],
                                startPoint: .topLeading,
                                endPoint: .bottomTrailing
                            )
                        )
                }
            }
            .overlay {
                RoundedRectangle(cornerRadius: cornerRadius, style: .continuous)
                    .strokeBorder(
                        LinearGradient(
                            colors: [
                                Color.white.opacity(0.42),
                                Color.white.opacity(0.12),
                                glowColor.opacity(0.22)
                            ],
                            startPoint: .topLeading,
                            endPoint: .bottomTrailing
                        ),
                        lineWidth: 1
                    )
            }
            .shadow(color: Color.black.opacity(0.28), radius: 14, x: 0, y: 6)
            .shadow(color: glowColor.opacity(0.12), radius: 16, x: 0, y: 0)
    }
}

extension View {
    func cardStyle(padding: CGFloat = 16, cornerRadius: CGFloat = 14, glowColor: Color) -> some View {
        modifier(LiquidGlassModifier(padding: padding, cornerRadius: cornerRadius, glowColor: glowColor))
    }
}

/// Deep seasonal backdrop with ambient bokeh orbs and 30fps theme-matched particles.
struct SeasonalBackground: View {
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

    private let particles: [Particle] = (0..<42).map { i in
        let seed = Double(i * 97 + 13)
        return Particle(
            xRatio: (seed * 0.6180339887).truncatingRemainder(dividingBy: 1.0),
            speed: 18 + Double(i % 7) * 5,
            size: 2.0 + Double(i % 4) * 1.1,
            drift: 8 + Double(i % 5) * 4,
            phase: Double(i) * 0.7,
            opacity: 0.22 + Double(i % 5) * 0.08,
            spin: (i % 2 == 0 ? 1.0 : -1.0) * (0.6 + Double(i % 5) * 0.22),
            variant: i % 6
        )
    }

    var body: some View {
        ZStack {
            LinearGradient(
                colors: [theme.bgTop, theme.bgBottom],
                startPoint: .topLeading,
                endPoint: .bottomTrailing
            )
            .ignoresSafeArea()

            // Ambient bokeh orbs matching usbtest layout
            GeometryReader { geo in
                Circle()
                    .fill(theme.primary.opacity(0.24))
                    .frame(width: 360, height: 360)
                    .blur(radius: 90)
                    .position(x: geo.size.width * 0.18, y: geo.size.height * 0.18)

                Circle()
                    .fill(theme.secondary.opacity(0.20))
                    .frame(width: 340, height: 340)
                    .blur(radius: 95)
                    .position(x: geo.size.width * 0.85, y: geo.size.height * 0.22)

                Circle()
                    .fill(theme.accent.opacity(0.14))
                    .frame(width: 300, height: 300)
                    .blur(radius: 95)
                    .position(x: geo.size.width * 0.55, y: geo.size.height * 0.88)
            }
            .ignoresSafeArea()

            // 30fps theme-specific ambient particles
            TimelineView(.animation(minimumInterval: 1.0 / 30.0)) { timeline in
                Canvas { context, size in
                    let t = timeline.date.timeIntervalSinceReferenceDate
                    let heightSpan = max(size.height + 28, 120)

                    for p in particles {
                        let driftOffset = sin(t * 0.9 + p.phase) * p.drift
                        let angle = t * p.spin + p.phase

                        switch theme {
                        case .spring:
                            // Gently swaying, rotated cherry blossom petals
                            let y = (t * p.speed + p.phase * 60).truncatingRemainder(dividingBy: heightSpan) - 14
                            let x = p.xRatio * size.width + driftOffset * 1.35
                            let color: Color = p.variant == 0 ? .white : (p.variant % 2 == 0 ? theme.primary : theme.primary.opacity(0.85))
                            var local = context
                            local.translateBy(x: x, y: y)
                            local.rotate(by: .radians(angle))
                            let rect = CGRect(x: -p.size * 1.15, y: -p.size * 0.65, width: p.size * 2.3, height: p.size * 1.3)
                            local.fill(Path(ellipseIn: rect), with: .color(color.opacity(p.opacity + 0.08)))

                        case .summer:
                            // Upward-drifting glowing fireflies / sun motes
                            let rawY = (t * (p.speed * 0.65) + p.phase * 70).truncatingRemainder(dividingBy: heightSpan)
                            let y = size.height + 14 - rawY
                            let x = p.xRatio * size.width + driftOffset
                            let pulse = 0.35 + 0.65 * (0.5 + 0.5 * sin(t * 2.6 + p.phase * 2.0))
                            let color = p.variant % 3 == 0 ? theme.primary : theme.accent
                            let r = p.size * 0.9
                            let glowRect = CGRect(x: x - r * 2.2, y: y - r * 2.2, width: r * 4.4, height: r * 4.4)
                            context.fill(Path(ellipseIn: glowRect), with: .color(color.opacity(p.opacity * pulse * 0.35)))
                            let coreRect = CGRect(x: x - r * 0.7, y: y - r * 0.7, width: r * 1.4, height: r * 1.4)
                            context.fill(Path(ellipseIn: coreRect), with: .color(color.opacity(min(1.0, p.opacity * pulse * 1.5))))

                        case .autumn:
                            // Tumbling diamond/leaf shapes drifting diagonally downward
                            let y = (t * (p.speed * 0.92) + p.phase * 64).truncatingRemainder(dividingBy: heightSpan) - 14
                            let baseX = (p.xRatio * size.width + t * 10).truncatingRemainder(dividingBy: max(size.width + 30, 100)) - 15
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
                            // Crisp falling snow dots + occasional 6-ray star crystal sparkles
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
                            // Rising glowing pumpkin/purple embers + drifting bat-wing/crescent accents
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
                                let halo = CGRect(x: x - r * 2.0, y: y - r * 2.0, width: r * 4.0, height: r * 4.0)
                                context.fill(Path(ellipseIn: halo), with: .color(emberColor.opacity(p.opacity * flicker * 0.35)))
                                let core = CGRect(x: x - r * 0.65, y: y - r * 0.65, width: r * 1.3, height: r * 1.3)
                                context.fill(Path(ellipseIn: core), with: .color(emberColor.opacity(min(1.0, p.opacity * 1.25))))
                            }

                        case .christmas:
                            // Exact gentle snowfall matching usbtest + occasional soft golden sparkles
                            let y = (t * p.speed + p.phase * 60).truncatingRemainder(dividingBy: heightSpan) - 10
                            let x = p.xRatio * size.width + driftOffset
                            if p.variant == 0 {
                                let pulse = 0.45 + 0.55 * sin(t * 2.8 + p.phase)
                                let r = p.size * 1.1
                                let halo = CGRect(x: x - r * 1.7, y: y - r * 1.7, width: r * 3.4, height: r * 3.4)
                                context.fill(Path(ellipseIn: halo), with: .color(theme.accent.opacity(p.opacity * pulse * 0.45)))
                                let core = CGRect(x: x - r * 0.6, y: y - r * 0.6, width: r * 1.2, height: r * 1.2)
                                context.fill(Path(ellipseIn: core), with: .color(theme.accent.opacity(min(1.0, (p.opacity + 0.2) * pulse))))
                            } else {
                                let rect = CGRect(x: x, y: y, width: p.size, height: p.size)
                                context.fill(Path(ellipseIn: rect), with: .color(Color.white.opacity(p.opacity)))
                            }

                        case .easter:
                            // Gently floating pastel oval/egg confetti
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
            .allowsHitTesting(false)
            .ignoresSafeArea()
        }
    }
}

/// Subtle string of 7 pulsing glowing lights for the sidebar edition header.
struct ThemeAccentStrip: View {
    let theme: SeasonalTheme

    var body: some View {
        TimelineView(.animation(minimumInterval: 1.0 / 12.0)) { timeline in
            let t = timeline.date.timeIntervalSinceReferenceDate
            HStack(spacing: 8) {
                ForEach(Array(theme.stripColors.enumerated()), id: \.offset) { idx, color in
                    let pulse = 0.55 + 0.45 * sin(t * 2.2 + Double(idx) * 0.9)
                    Circle()
                        .fill(color.opacity(pulse))
                        .frame(width: 6, height: 6)
                        .shadow(color: color.opacity(0.9 * pulse), radius: 6)
                        .shadow(color: color.opacity(0.5 * pulse), radius: 12)
                }
            }
        }
    }
}

/// Glowing Liquid Glass capsule badge styled like usbtest's ProtocolBadge.
struct GlassBadge: View {
    let text: String
    let color: Color
    var symbol: String? = nil

    var body: some View {
        HStack(spacing: 6) {
            if let symbol {
                Image(systemName: symbol)
                    .font(.caption2.weight(.semibold))
                    .shadow(color: color.opacity(0.85), radius: 4)
            } else {
                Circle()
                    .fill(color)
                    .frame(width: 7, height: 7)
                    .shadow(color: color.opacity(0.95), radius: 5)
            }
            Text(text)
                .font(.caption.monospacedDigit().weight(.semibold))
        }
        .padding(.horizontal, 10)
        .padding(.vertical, 4)
        .background(.ultraThinMaterial, in: Capsule())
        .background(color.opacity(0.16), in: Capsule())
        .overlay(
            Capsule().strokeBorder(color.opacity(0.55), lineWidth: 1)
        )
        .foregroundStyle(color)
        .shadow(color: color.opacity(0.32), radius: 8, x: 0, y: 0)
    }
}

/// Glowing Liquid Glass metric tile styled like usbtest's SpeedTestView.metricTile.
struct MetricTile: View {
    let title: String
    let value: String
    let unit: String
    let color: Color

    var body: some View {
        VStack(alignment: .leading, spacing: 4) {
            Text(title)
                .font(.caption)
                .foregroundStyle(.secondary)
            Text(value)
                .font(.system(size: 22, weight: .bold, design: .rounded).monospacedDigit())
                .foregroundStyle(color)
                .shadow(color: color.opacity(0.65), radius: 8)
                .lineLimit(1)
                .minimumScaleFactor(0.75)
            Text(unit)
                .font(.caption2)
                .foregroundStyle(.secondary)
                .lineLimit(1)
        }
        .frame(maxWidth: .infinity, alignment: .leading)
        .padding(12)
        .background(.ultraThinMaterial, in: RoundedRectangle(cornerRadius: 12, style: .continuous))
        .background(color.opacity(0.12), in: RoundedRectangle(cornerRadius: 12, style: .continuous))
        .overlay(
            RoundedRectangle(cornerRadius: 12, style: .continuous)
                .strokeBorder(color.opacity(0.42), lineWidth: 1)
        )
        .shadow(color: color.opacity(0.18), radius: 10)
    }
}
