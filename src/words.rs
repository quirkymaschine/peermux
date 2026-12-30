//! Words for generated alias names. A name made of four of them is a
//! label that is easy to say and unlikely to be taken, not a secret.

pub const WORDS: [&str; 256] = [
    "amber", "anchor", "apple", "april", "arrow", "aspen", "atlas", "autumn", "badge", "baker", "bamboo", "banjo", "basil", "beach", "beacon",
    "berry", "birch", "bison", "blossom", "bolt", "border", "breeze", "brick", "bridge", "brook", "cabin", "cactus", "camel", "candle", "canyon",
    "cedar", "chalk", "cherry", "chest", "cider", "cliff", "clover", "cobalt", "comet", "copper", "coral", "cotton", "crane", "creek", "cricket",
    "crown", "daisy", "dawn", "delta", "denim", "desert", "dove", "drift", "dune", "eagle", "echo", "ember", "falcon", "fennel", "fern", "field",
    "finch", "fjord", "flint", "forest", "fox", "frost", "garden", "garnet", "ginger", "glacier", "grove", "harbor", "hazel", "heron", "hickory",
    "hill", "honey", "horizon", "ivory", "jade", "jasper", "juniper", "kettle", "kite", "lagoon", "lake", "lantern", "larch", "laurel", "lemon",
    "lilac", "linen", "lotus", "lunar", "magnet", "mango", "maple", "marble", "meadow", "melon", "mesa", "mint", "mirror", "moss", "mountain",
    "nectar", "north", "nutmeg", "oak", "oasis", "ocean", "olive", "onyx", "opal", "orbit", "orchid", "otter", "owl", "paddle", "panda", "pearl",
    "pebble", "pepper", "petal", "pine", "planet", "plum", "pond", "poppy", "prairie", "quartz", "quill", "rabbit", "rain", "raven", "reef", "ridge",
    "river", "robin", "rocket", "saffron", "sage", "sail", "salmon", "sand", "sierra", "silver", "sky", "slate", "snow", "sorrel", "spark", "spruce",
    "star", "stone", "storm", "summer", "sunset", "swan", "tango", "teal", "thistle", "thunder", "tide", "timber", "topaz", "trail", "tulip",
    "tundra", "valley", "velvet", "violet", "walnut", "wave", "willow", "winter", "wren", "yarrow", "zephyr", "acorn", "alpine", "badger", "barley",
    "bluff", "boulder", "bramble", "canoe", "caper", "cascade", "cinder", "citrus", "clay", "cocoa", "compass", "cove", "crystal", "cypress",
    "dahlia", "dolphin", "elm", "feather", "fig", "flame", "gale", "gecko", "granite", "harvest", "hawk", "heather", "indigo", "iris", "island",
    "ivy", "koala", "lark", "lava", "lichen", "lily", "linden", "lynx", "mallow", "marsh", "mist", "moon", "myrtle", "nettle", "nova", "oriole",
    "osprey", "palm", "parsley", "peach", "pelican", "quail", "quince", "reed", "rowan", "rye", "shell", "shore", "sparrow", "sprout", "steppe",
    "sumac", "thyme", "torch", "turtle", "umber", "vale", "vine", "vista", "wheat", "wolf", "zinnia", "anise",
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_words_are_distinct_plain_and_short() {
        let mut seen = std::collections::HashSet::new();
        for w in WORDS {
            assert!(seen.insert(w), "{w} twice");
            assert!((3..=9).contains(&w.len()) && w.chars().all(|c| c.is_ascii_lowercase()), "{w}");
        }
    }
}
