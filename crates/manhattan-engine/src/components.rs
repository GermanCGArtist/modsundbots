//! The extra data an item can carry on the wire (its data components, Minecraft 26.3): how long each kind is.
//!
//! The kinds have no length in front of them. A bot that does not know one cannot read what comes after it: one ominous
//! bottle in a supply chest hid the four pickaxes behind it from all bots.

use crate::wire::num;
use Form::*;
use anyhow::{Result, bail, ensure};

/// What a kind of data is made of.
enum Form {
    /// a VarInt
    V,
    /// that many bytes
    B(usize),
    /// a text
    S,
    /// an NBT tag without a name
    N,
    /// a count and that many
    L(&'static Form),
    /// a flag, and it if set
    O(&'static Form),
    /// one after the other
    T(&'static [Form]),
    /// an entry of a registry, or written out
    H(&'static Form),
    /// a tag of a registry, or a list of its entries
    Set,
    /// a flag, and the first if set, else the second
    Either(&'static Form, &'static Form),
    /// an item in an item
    Item,
    /// strength, length and flags of an effect, and the same again for the one it hides
    Effect,
    /// how an attribute is shown
    Display,
}

const SOUND: Form = T(&[S, O(&B(4))]);
const BOOM: Form = T(&[V, L(&B(4)), L(&B(4)), B(1), B(1)]);
const PROPERTIES: Form = L(&T(&[S, S, O(&S)]));

/// So many kinds there are.
pub const KINDS: usize = 122;

/// The form of a kind of data by its number in the registry. None: not known here.
#[rustfmt::skip]
fn form(kind: usize) -> Option<&'static Form> {
    Some(match kind {
        // custom_data, custom_name, item_name, intangible_projectile, map_decorations, debug_stick_state,
        // bucket_entity_data, recipes, lock, container_loot
        0 | 6 | 9 | 22 | 49 | 59 | 61 | 68 | 81 | 82 => &N,
        // max_stack_size, max_damage, damage, rarity, repair_cost, enchantable, additional_trade_cost, dye, map_id,
        // map_post_processing, ominous_bottle_amplifier, base_color, wolf/collar, fox/variant, salmon/size,
        // parrot/variant, tropical_fish/pattern, tropical_fish/base_color, tropical_fish/pattern_color, mooshroom/variant,
        // rabbit/variant, horse/variant, llama/variant, axolotl/variant, cat/collar, sheep/color, shulker/color,
        // cushion/color
        1 | 2 | 3 | 12 | 19 | 31 | 42 | 46 | 48 | 50 | 65 | 75 | 91 | 92 | 93 | 94 | 95 | 96 | 97 | 98 | 99 | 108 | 110 | 111 | 114 | 115 | 116 | 121 => &V,
        // unbreakable, creative_slot_lock, glider, waxed
        4 | 20 | 34 | 120 => &T(&[]),
        // use_effects
        5 => &T(&[B(1), B(1), B(4)]),
        // minimum_attack_charge, dyed_color, potion_duration_scale
        7 | 47 | 54 => &B(4),
        // item_model, tooltip_style, note_block_sound
        10 | 35 | 73 => &S,
        // lore
        11 => &L(&N),
        // enchantments, stored_enchantments, suspicious_stew_effects
        13 | 45 | 55 => &L(&T(&[V, V])),
        // attribute_modifiers
        16 => &L(&T(&[V, S, B(8), V, V, Display])),
        // custom_model_data
        17 => &T(&[L(&B(4)), L(&B(1)), L(&S), L(&B(4))]),
        // tooltip_display
        18 => &T(&[B(1), L(&V)]),
        // enchantment_glint_override
        21 => &B(1),
        // food
        23 => &T(&[V, B(4), B(1)]),
        // use_cooldown
        26 => &T(&[B(4), O(&S)]),
        // weapon
        29 => &T(&[V, B(4)]),
        // repairable, provides_banner_patterns
        33 | 67 => &Set,
        // attack_animation, interact_animation
        40 | 41 => &T(&[V, V]),
        // charged_projectiles, bundle_contents
        51 | 52 => &L(&Item),
        // potion_contents
        53 => &T(&[O(&V), O(&B(4)), L(&T(&[V, Effect])), O(&S)]),
        // writable_book_content
        56 => &L(&T(&[S, O(&S)])),
        // written_book_content
        57 => &T(&[S, O(&S), S, V, L(&T(&[N, O(&N)])), B(1)]),
        // trim
        58 => &T(&[H(&T(&[S, N])), H(&T(&[S, N, B(1)]))]),
        // entity_data, block_entity_data
        60 | 62 => &T(&[V, N]),
        // instrument
        63 => &H(&T(&[H(&SOUND), B(4), B(4), V, N])),
        // lodestone_tracker
        69 => &T(&[O(&T(&[S, B(8)])), B(1)]),
        // firework_explosion
        70 => &BOOM,
        // fireworks
        71 => &T(&[V, L(&BOOM)]),
        // profile
        72 => &T(&[Either(&T(&[B(16), S, PROPERTIES]), &T(&[O(&S), O(&B(16)), PROPERTIES])), O(&S), O(&S), O(&S), O(&B(1))]),
        // banner_patterns
        74 => &L(&T(&[H(&T(&[S, S])), V])),
        // pot_decorations
        76 => &T(&[O(&Item), O(&Item), O(&Item), O(&Item)]),
        // container
        77 => &L(&O(&Item)),
        // block_state
        78 => &L(&T(&[S, S])),
        // bees
        79 => &L(&T(&[V, N, V, V])),
        // break_sound
        83 => &H(&SOUND),
        // sign_text_front, sign_text_back
        118 | 119 => &T(&[N, N, N, N, O(&T(&[N, N, N, N])), V, B(1)]),
        // villager_food, villager/variant, wolf/variant, wolf/sound_variant, pig/variant, pig/sound_variant, cow/variant, cow/sound_variant, chicken/variant, chicken/sound_variant, zombie_nautilus/variant, frog/variant, cat/variant, cat/sound_variant, provides_pottery_pattern
        44 | 88 | 89 | 90 | 100 | 101 | 102 | 103 | 104 | 105 | 106 | 107 | 112 | 113 | 117 => &V,
        // damage_resistant
        27 => &Set,
        // use_remainder, sulfur_cube_content
        25 | 80 => &Item,
        // attack_range
        30 => &B(24),
        // tool
        28 => &T(&[L(&T(&[Set, O(&B(4)), O(&B(1))])), B(4), V, B(1)]),
        // piercing_weapon
        38 => &T(&[B(1), B(1), O(&H(&SOUND)), O(&H(&SOUND))]),
        // mob_visibility
        87 => &T(&[Set, B(4)]),
        // jukebox_playable
        66 => &H(&T(&[H(&SOUND), N, B(4), V])),
        _ => return None,
    })
}

fn take(b: &mut &[u8], n: usize) -> Result<()> {
    ensure!(b.len() >= n, "item data cut off");
    *b = &b[n..];
    Ok(())
}

fn flag(b: &mut &[u8]) -> Result<bool> {
    let on = b.first().copied();
    take(b, 1)?;
    match on {
        Some(0) => Ok(false),
        Some(1) => Ok(true),
        _ => bail!("no flag"),
    }
}

fn be(b: &mut &[u8], n: usize) -> Result<usize> {
    ensure!(b.len() >= n, "item data cut off");
    let v = b[..n].iter().fold(0, |v, x| v << 8 | usize::from(*x));
    take(b, n)?;
    Ok(v)
}

/// The payload of an NBT tag.
fn skip_tag(b: &mut &[u8], tag: usize, deep: u32) -> Result<()> {
    ensure!(deep < 64, "item data nested too deep");
    match tag {
        0 => Ok(()),
        1 => take(b, 1),
        2 => take(b, 2),
        3 | 5 => take(b, 4),
        4 | 6 => take(b, 8),
        7 | 11 | 12 => {
            let n = be(b, 4)?;
            take(b, n * [1, 4, 8][if tag == 7 { 0 } else { tag - 10 }])
        }
        8 => {
            let n = be(b, 2)?;
            take(b, n)
        }
        9 => {
            let (of, n) = (be(b, 1)?, be(b, 4)?);
            ensure!(of != 0 || n == 0, "a list of nothing");
            for _ in 0..n {
                skip_tag(b, of, deep + 1)?;
            }
            Ok(())
        }
        10 => loop {
            let of = be(b, 1)?;
            if of == 0 {
                return Ok(());
            }
            let name = be(b, 2)?;
            take(b, name)?;
            skip_tag(b, of, deep + 1)?;
        },
        _ => bail!("no NBT tag"),
    }
}

/// Passes over one piece of data. False: there is a kind in it that is not known here.
fn skip_form(b: &mut &[u8], f: &Form, deep: u32) -> Result<bool> {
    ensure!(deep < 64, "item data nested too deep");
    let deep = deep + 1;
    match f {
        V => num(b).map(|_| true),
        B(n) => take(b, *n).map(|()| true),
        S => {
            let n = num(b)?;
            take(b, n).map(|()| true)
        }
        N => {
            let tag = be(b, 1)?;
            ensure!(tag != 0, "an empty tag");
            skip_tag(b, tag, 0).map(|()| true)
        }
        L(f) => {
            for _ in 0..num(b)? {
                if !skip_form(b, f, deep)? {
                    return Ok(false);
                }
            }
            Ok(true)
        }
        O(f) => Ok(!flag(b)? || skip_form(b, f, deep)?),
        T(all) => {
            for f in *all {
                if !skip_form(b, f, deep)? {
                    return Ok(false);
                }
            }
            Ok(true)
        }
        H(f) => Ok(num(b)? != 0 || skip_form(b, f, deep)?),
        Set => match num(b)? {
            0 => skip_form(b, &S, deep),
            n => {
                for _ in 1..n {
                    num(b)?;
                }
                Ok(true)
            }
        },
        Either(yes, no) => {
            let f = if flag(b)? { yes } else { no };
            skip_form(b, f, deep)
        }
        Item => {
            num(b)?;
            num(b)?;
            let (added, removed) = (num(b)?, num(b)?);
            for _ in 0..added {
                let Some(f) = form(num(b)?) else {
                    return Ok(false);
                };
                if !skip_form(b, f, deep)? {
                    return Ok(false);
                }
            }
            for _ in 0..removed {
                num(b)?;
            }
            Ok(true)
        }
        Effect => loop {
            num(b)?;
            num(b)?;
            take(b, 3)?;
            if !flag(b)? {
                return Ok(true);
            }
        },
        Display => match num(b)? {
            0 | 1 => Ok(true),
            2 => skip_form(b, &N, deep),
            _ => bail!("no way to show an attribute"),
        },
    }
}

/// Passes over an item's data of this kind. False: not known here. An error: not what it should be. `b` stays as it was then.
pub fn skip(b: &mut &[u8], kind: usize) -> Result<bool> {
    let mut rest = *b;
    let Some(f) = form(kind) else {
        return Ok(false);
    };
    let known = skip_form(&mut rest, f, 0)?;
    if known {
        *b = rest;
    }
    Ok(known)
}
