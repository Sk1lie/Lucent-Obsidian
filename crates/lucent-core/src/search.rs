//! Local "smart" search for Settings and the widget catalog (`src/lib/smartSearch.ts`): words in any order, accents /
//! case ignored, one typo tolerated (two on long words), filler words dropped, synonym groups (FR + EN) so « cacher la
//! barre » finds « Masquer automatiquement le dock ». No model, no network.
//!
//! One deliberate difference: words are split on any non-letter, not on non-ASCII, so Arabic, Russian and CJK labels
//! are searchable too (the WebView drops every non-Latin word).

use std::collections::HashMap;
use std::sync::OnceLock;

/// Lower case without accents (« Météo » -> « meteo »): `fold` of smartSearch.ts (NFD minus combining marks).
pub fn fold(text: &str) -> String {
    text.chars()
        .flat_map(char::to_lowercase)
        .filter(|c| !('\u{300}'..='\u{36f}').contains(c))
        .map(|c| match c {
            'à' | 'á' | 'â' | 'ã' | 'ä' | 'å' | 'ā' | 'ă' | 'ą' => 'a',
            'ç' | 'ć' | 'č' => 'c',
            'ď' => 'd',
            'è' | 'é' | 'ê' | 'ë' | 'ē' | 'ė' | 'ę' | 'ě' => 'e',
            'ğ' => 'g',
            'ì' | 'í' | 'î' | 'ï' | 'ī' | 'į' | 'ı' => 'i',
            'ľ' | 'ł' => 'l',
            'ñ' | 'ń' | 'ň' => 'n',
            'ò' | 'ó' | 'ô' | 'õ' | 'ö' | 'ō' | 'ő' => 'o',
            'ř' | 'ŕ' => 'r',
            'ś' | 'š' | 'ş' => 's',
            'ť' | 'ţ' => 't',
            'ù' | 'ú' | 'û' | 'ü' | 'ū' | 'ů' | 'ű' => 'u',
            'ý' | 'ÿ' => 'y',
            'ź' | 'ż' | 'ž' => 'z',
            c => c,
        })
        .collect()
}

const STOP: &str = "le la les l un une des de du d a au aux et ou en dans sur pour par avec sans que qui quoi je j tu il on me ma mon mes ce cet cette ces se sa son veux voudrais faire mettre comment est c the a an of to in on for with and or how i want my is be make set";

/// Each group: words that mean the same thing here. Folded, singular. Same groups, same order as smartSearch.ts.
const GROUPS: &[&str] = &[
    "cacher masquer disparaitre invisible hide hidden autohide auto retirer replier enlever effacer glisser vanish disappear collapse",
    "barre dock bar taskbar capsule pill tache panneau panel menu",
    "musique media lecteur chanson son music song player spotify liner pochette cover titre morceau track album artiste artist playlist lecture play pause suivant precedent next previous",
    "transparent transparence translucide clair verre glass frost givre flou blur opacite opacity liquide liquid vitre see through",
    "couleur teinte tint accent color colour ambiance nuance palette rouge bleu vert violet rose orange red blue green purple pink",
    "theme sombre dark noir black blanc white light mode style apparence appearance look design oled nuit night jour day",
    "demarrage demarrer lancer startup login boot session allumage ouverture automatique launch start autostart",
    "langue language francais anglais french english traduction translate arabe espagnol allemand lang",
    "taille hauteur grand petit grandeur size height big small large agrandir retrecir dimension epaisseur zoom",
    "position haut bas gauche droite top bottom left right bord edge cote side emplacement placer deplacer move ecran moniteur screen monitor",
    "pleinecran plein jeu game fullscreen film video gaming jouer",
    "notification dnd deranger silence toast alerte alert rappel reminder focus concentration muet notif",
    "animation genie minimiser reduire minimize effet effect transition fenetre window anime",
    "usb cle disque eject ejecter drive stick peripherique device externe external stockage storage",
    "meteo weather temps temperature pluie soleil sun rain ville city climat prevision forecast lever coucher sunrise sunset",
    "calendrier agenda evenement reunion meeting calendar rendezvous event planning ics outlook google jour",
    "ia ai claude chatgpt gemini quota usage limite limit openai anthropic deepseek grok glm token credit",
    "cpu processeur ram memoire gpu performance systeme system monitor moniteur carte graphique vram coeur core charge load utilisation ressource resource",
    "pressepapiers presse papiers clipboard copier coller copy paste historique history copie",
    "volume audio sound hautparleur speaker micro microphone casque headphone sortie output mixeur mixer bruit",
    "image gif photo banniere banner cadre frame picture fond wallpaper discord webp png",
    "arrondi coin rayon radius corner rond round courbe",
    "horloge heure clock time date montre minuteur timer chrono pomodoro compte countdown",
    "batterie battery charge energie power alimentation autonomie pile",
    "reseau wifi internet network ethernet connexion connection debit vitesse speed bluetooth vpn",
    "luminosite brightness lumiere eclairage sombre clarte",
    "application app logiciel programme icone icon epingle pin raccourci lanceur launcher ouvrir open",
    "restaurer restore reparer windows remettre retablir reset reinitialiser defaut default repair",
    "quitter fermer close quit exit arreter stop tuer kill",
    "bureau desktop fond afficher show windows",
    "recherche chercher trouver search find rechercher",
    "tache todo liste list note memo checklist rappel",
    "compte account connexion login signin identifiant cle key api token mot passe password",
    "mise jour update version nouveau new telecharger download",
    "raccourci clavier keyboard shortcut hotkey touche key",
    "automatisation automation regle rule auto seuil threshold",
];

/// Word -> every word sharing a group with it (« cle » is both a USB stick and an API key).
fn synonyms() -> &'static HashMap<&'static str, Vec<&'static str>> {
    static MAP: OnceLock<HashMap<&'static str, Vec<&'static str>>> = OnceLock::new();
    MAP.get_or_init(|| {
        let mut map: HashMap<&str, Vec<&str>> = HashMap::new();
        for group in GROUPS {
            for word in group.split(' ') {
                let list = map.entry(word).or_default();
                for w in group.split(' ') {
                    if !list.contains(&w) {
                        list.push(w);
                    }
                }
            }
        }
        map
    })
}

fn words(text: &str) -> Vec<String> {
    fold(text).split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).map(String::from).collect()
}

/// Plural / feminine endings are noise for matching (« icônes » = « icone », « cachée » = « cache »).
fn stem(word: &str) -> &str {
    if word.chars().count() <= 4 {
        return word;
    }
    ["es", "s", "x", "e"].iter().find_map(|end| word.strip_suffix(end)).unwrap_or(word)
}

/// Levenshtein distance, stopped early once it exceeds `max`.
fn distance(a: &str, b: &str, max: usize) -> usize {
    let (a, b): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
    if a.len().abs_diff(b.len()) > max {
        return max + 1;
    }
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    for i in 1..=a.len() {
        let mut row = vec![i; b.len() + 1];
        let mut best = i;
        for j in 1..=b.len() {
            row[j] = (prev[j] + 1).min(row[j - 1] + 1).min(prev[j - 1] + usize::from(a[i - 1] != b[j - 1]));
            best = best.min(row[j]);
        }
        if best > max {
            return max + 1;
        }
        prev = row;
    }
    prev[b.len()]
}

/// Synonym group of a word, also for its conjugations (« disparaisse » -> « disparaitre »: same first 6 letters).
fn group_of(q: &str) -> Option<&'static [&'static str]> {
    let map = synonyms();
    if let Some(g) = map.get(q).or_else(|| map.get(stem(q))) {
        return Some(g);
    }
    if q.chars().count() < 6 {
        return None;
    }
    let head: String = q.chars().take(6).collect();
    // First word in group order, as the WebView's Map iterates.
    GROUPS.iter().flat_map(|g| g.split(' ')).find(|w| w.chars().count() >= 6 && w.starts_with(&head)).and_then(|w| map.get(w)).map(Vec::as_slice)
}

/// How well one query word matches one text word: 3 exact, 2 prefix / synonym, 1 typo, 0 none.
fn word_score(q: &str, w: &str) -> u32 {
    let n = q.chars().count();
    if q == w || stem(q) == stem(w) {
        return 3;
    }
    // Non-Latin scripts: CJK labels have no spaces, a query word may sit inside one.
    if (n >= 3 && w.starts_with(q)) || (!q.is_ascii() && w.contains(q)) {
        return 2;
    }
    if group_of(q).is_some_and(|g| g.contains(&w) || g.contains(&stem(w))) {
        return 2;
    }
    let max = if n >= 7 { 2 } else { 1 };
    if n >= 4 && distance(q, w, max) <= max {
        return 1;
    }
    0
}

/// Score of `texts` (label, hint, keywords…) for `query`; 0 means no match. Every meaningful query word must match
/// some word of the texts, so more words narrow the results like a normal search box.
pub fn score(query: &str, texts: &[&str]) -> u32 {
    let qs: Vec<String> = words(query).into_iter().filter(|w| !STOP.split(' ').any(|s| s == w)).collect();
    if qs.is_empty() {
        return 0;
    }
    let mut ws: Vec<String> = texts.iter().flat_map(|t| words(t)).collect();
    ws.sort_unstable();
    ws.dedup();
    let mut total = 0;
    for q in &qs {
        let best = ws.iter().map(|w| word_score(q, w)).max().unwrap_or(0);
        if best == 0 {
            return 0;
        }
        total += best;
    }
    total
}

/// `items` that match `query`, best first (stable for equal scores): `smartFilter`.
pub fn filter<T>(items: Vec<T>, query: &str, texts: impl Fn(&T) -> Vec<String>) -> Vec<T> {
    let mut scored: Vec<(u32, T)> = items
        .into_iter()
        .filter_map(|item| {
            let t = texts(&item);
            let s = score(query, &t.iter().map(String::as_str).collect::<Vec<_>>());
            (s > 0).then_some((s, item))
        })
        .collect();
    scored.sort_by(|a, b| b.0.cmp(&a.0));
    scored.into_iter().map(|(_, item)| item).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn synonyms_typos_and_word_order() {
        assert!(score("cacher la barre", &["Masquer automatiquement le dock"]) > 0);
        assert!(score("MÉTÉO", &["Météo"]) == 3);
        assert!(score("weathr", &["Weather"]) > 0, "one typo");
        assert!(score("calandrier", &["Calendrier"]) > 0, "typo on a long word");
        assert!(score("dock hide", &["Hide the dock automatically"]) > 0, "any order");
        assert_eq!(score("weather pizza", &["Weather"]), 0, "every word must match");
        assert_eq!(score("le la", &["Weather"]), 0, "only filler words");
        assert!(score("disparaisse", &["Masquer le dock"]) > 0, "conjugation finds its group");
        assert!(score("погода", &["Погода на неделю"]) > 0 && score("天气", &["天气预报"]) > 0, "non-Latin words");
        assert_eq!(fold("İstanbul Ünlü"), "istanbul unlu");
    }

    #[test]
    fn filter_ranks_exact_before_synonym_and_keeps_order() {
        let items = vec!["Masquer le dock", "Weather", "Hide dock", "Hide"];
        assert_eq!(filter(items, "hide", |s| vec![s.to_string()]), ["Hide dock", "Hide", "Masquer le dock"]);
    }
}
