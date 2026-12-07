import Foundation

enum EmberLocalization {
    static var language: String {
        Bundle.main.preferredLocalizations.first ?? "en"
    }
}

func L(_ english: String, _ arguments: CVarArg...) -> String {
    let format = Bundle.main.localizedString(forKey: english, value: english, table: nil)
    guard !arguments.isEmpty else { return format }
    return String(format: format, locale: Locale.current, arguments: arguments)
}
