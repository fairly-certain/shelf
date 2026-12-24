//! Vocabulary for the made-up history. The head is ordinary language in rough order of frequency.
//! The tail is invented, so the same few thousand words are not in every clip.

use crate::dice::Dice;

const ENGLISH: &str = "the of and to a in is you that it for on with as are this be was have not \
I at or from by but can an if we your all will they what so there my one has more when which do \
their about would up no out just like time how some been get other could make than then into its \
also our any only new now over these people use may work first see way because who know need want \
where them back after even most here should each two through before between good much think very \
such file same does error code data change run test set right still add page both list name part \
using look user under down take while being day find call line build help show point last long \
number state open without start end next team every check server read issue again service great \
around better system something local place able case version however today question second thing \
process project few order small support since against always end important information different \
problem possible never create another keep give during later though message request value write \
until plan email update group school week meeting product please thanks review design company \
high level public within order customer already idea report access account window screen button \
memory search model window result order language simple press large house water world country \
morning evening street garden winter summer market station office teacher student library river \
bread coffee dinner kitchen bicycle train ticket holiday weather letter paper picture music story \
invoice contract budget payment address phone delivery receipt deadline schedule calendar draft \
summary decision agreement policy security password network database query index table column \
function return string struct import export async await thread buffer cache compile deploy branch \
commit merge pull docker cluster node container script config release bug feature ticket sprint \
cannot really probably actually usually sometimes maybe together quickly clearly almost enough \
above below inside outside across behind near far early late young old short long heavy light \
warm cold clean empty quiet loud bright dark green blue red black white yellow orange silver";

const IRISH: &str = "agus an na ar le do go bhí tá sé sí ní mar ach nó más féin seo sin aon dhá \
lá oíche maidin tráthnóna fáilte buíochas slán scoil múinteoir teanga Gaeilge Éireann baile teach \
sráid bóthar farraige abhainn sliabh páiste máthair athair deartháir deirfiúr obair ceist freagra \
léigh scríobh éist labhair tuig cuimhnigh amárach inné inniu seachtain bliain mór beag maith dona";

const POLISH: &str = "i w na z do się nie że to jest jak ale po co tak za od ma już tylko być może \
czy dla był przez jego jej są bardzo kiedy jeszcze wszystko teraz tutaj dzień dobry dziękuję \
proszę szkoła nauczyciel język książka ulica miasto woda chleb mleko zażółć gęślą jaźń łódź żółty \
źródło ćwiczenie śnieg wiosna jesień zima lato rodzina siostra brat praca pytanie odpowiedź";

const ARABIC: &str = "في من على إلى أن هذا هذه التي الذي كان ما لا هو هي مع عن كل بعد قبل بين \
يوم شكرا مرحبا مدرسة معلم لغة كتاب شارع مدينة ماء خبز بيت باب نافذة صباح مساء سؤال جواب عمل \
وقت عام شهر أسبوع كبير صغير جديد قديم جميل طريق بحر نهر جبل عائلة أخ أخت";

const HEADS: &[&str] = &[
    "ba", "co", "de", "fi", "gra", "hy", "in", "jo", "ka", "lu", "me", "no", "or", "pre", "qui",
    "re", "sta", "tri", "un", "vo", "wa", "xe", "yo", "za", "che", "sli", "ble", "pro", "sub",
    "ex",
];
const MIDDLES: &[&str] = &[
    "ra", "len", "mi", "tor", "vel", "sen", "pa", "dri", "gon", "ta", "ki", "mor", "ne", "lla",
    "bis", "ver", "cu", "sha", "po", "ti",
];
const TAILS: &[&str] = &[
    "tion", "ment", "er", "ing", "ed", "ly", "ness", "able", "ic", "al", "ism", "ity", "ous",
    "ure", "ant", "", "s", "or", "et", "ix",
];

/// How many invented words follow the English ones.
const TAIL_WORDS: usize = 30_000;

/// Which language a clip is written in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tongue {
    English,
    Irish,
    Polish,
    Arabic,
}

/// Every word with how often it turns up. Word `n` is about `n` times rarer than the first, which
/// is how real text behaves.
#[derive(Debug)]
pub struct Vocabulary {
    english: Ranked,
    irish: Ranked,
    polish: Ranked,
    arabic: Ranked,
}

#[derive(Debug)]
struct Ranked {
    words: Vec<String>,
    /// Running totals of whole-number weights, so every machine picks the same words.
    totals: Vec<u64>,
}

impl Ranked {
    fn new(words: Vec<String>) -> Self {
        let mut sum = 0;
        let totals = (0u64..)
            .zip(&words)
            .map(|(rank, _)| {
                sum += (1 << 32) / (rank + 3);
                sum
            })
            .collect();
        Self { words, totals }
    }

    fn pick(&self, dice: &mut Dice) -> &str {
        let at = dice.below(self.totals.last().copied().unwrap_or(1));
        let rank = self.totals.partition_point(|total| *total <= at);
        self.words.get(rank).map_or("", String::as_str)
    }
}

impl Vocabulary {
    /// The invented tail comes from `dice`, so two seeds share a language and not its rare words.
    pub fn new(dice: &mut Dice) -> Self {
        let mut english: Vec<String> = Vec::with_capacity(TAIL_WORDS + 400);
        for word in ENGLISH.split_whitespace() {
            if !english.iter().any(|known| known == word) {
                english.push(word.to_owned());
            }
        }
        for _ in 0..TAIL_WORDS {
            let mut word = dice.choose(HEADS).to_string();
            for _ in 0..=dice.below(2) {
                word.push_str(dice.choose(MIDDLES));
            }
            word.push_str(dice.choose(TAILS));
            english.push(word);
        }
        let own = |words: &str| Ranked::new(words.split_whitespace().map(str::to_owned).collect());
        Self {
            english: Ranked::new(english),
            irish: own(IRISH),
            polish: own(POLISH),
            arabic: own(ARABIC),
        }
    }

    pub fn word(&self, tongue: Tongue, dice: &mut Dice) -> &str {
        match tongue {
            Tongue::English => &self.english,
            Tongue::Irish => &self.irish,
            Tongue::Polish => &self.polish,
            Tongue::Arabic => &self.arabic,
        }
        .pick(dice)
    }

    /// The English word at `rank`, 0 being the commonest.
    pub fn at_rank(&self, rank: usize) -> &str {
        self.english.words.get(rank).map_or("", String::as_str)
    }
}
