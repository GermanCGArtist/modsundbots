//! Westside crafting planner and villager trading ledger.
//!
//! Ported from Java `dev.westside.*` (`Recipe`, `Recipes`, `CraftPlanner`, `Chain`, `Ledger`).

use serde::{Deserialize, Serialize};
use std::collections::HashMap;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Recipe {
    pub output: String,
    pub output_count: u32,
    pub needs_table: bool,
    /// List of `(item_name, count_per_craft)`.
    pub ingredients: Vec<(String, u32)>,
}

/// Core vanilla crafting recipes used by Manhattan bots.
pub fn builtin_recipes() -> Vec<Recipe> {
    vec![
        Recipe {
            output: "oak_planks".into(),
            output_count: 4,
            needs_table: false,
            ingredients: vec![("oak_log".into(), 1)],
        },
        Recipe {
            output: "stick".into(),
            output_count: 4,
            needs_table: false,
            ingredients: vec![("oak_planks".into(), 2)],
        },
        Recipe {
            output: "crafting_table".into(),
            output_count: 1,
            needs_table: false,
            ingredients: vec![("oak_planks".into(), 4)],
        },
        Recipe {
            output: "torch".into(),
            output_count: 4,
            needs_table: false,
            ingredients: vec![("coal".into(), 1), ("stick".into(), 1)],
        },
        Recipe {
            output: "chest".into(),
            output_count: 1,
            needs_table: true,
            ingredients: vec![("oak_planks".into(), 8)],
        },
        Recipe {
            output: "furnace".into(),
            output_count: 1,
            needs_table: true,
            ingredients: vec![("cobblestone".into(), 8)],
        },
        Recipe {
            output: "bucket".into(),
            output_count: 1,
            needs_table: true,
            ingredients: vec![("iron_ingot".into(), 3)],
        },
        Recipe {
            output: "wooden_pickaxe".into(),
            output_count: 1,
            needs_table: true,
            ingredients: vec![("oak_planks".into(), 3), ("stick".into(), 2)],
        },
        Recipe {
            output: "stone_pickaxe".into(),
            output_count: 1,
            needs_table: true,
            ingredients: vec![("cobblestone".into(), 3), ("stick".into(), 2)],
        },
        Recipe {
            output: "iron_pickaxe".into(),
            output_count: 1,
            needs_table: true,
            ingredients: vec![("iron_ingot".into(), 3), ("stick".into(), 2)],
        },
        Recipe {
            output: "diamond_pickaxe".into(),
            output_count: 1,
            needs_table: true,
            ingredients: vec![("diamond".into(), 3), ("stick".into(), 2)],
        },
        Recipe {
            output: "iron_shovel".into(),
            output_count: 1,
            needs_table: true,
            ingredients: vec![("iron_ingot".into(), 1), ("stick".into(), 2)],
        },
        Recipe {
            output: "diamond_shovel".into(),
            output_count: 1,
            needs_table: true,
            ingredients: vec![("diamond".into(), 1), ("stick".into(), 2)],
        },
        Recipe {
            output: "iron_axe".into(),
            output_count: 1,
            needs_table: true,
            ingredients: vec![("iron_ingot".into(), 3), ("stick".into(), 2)],
        },
        Recipe {
            output: "diamond_axe".into(),
            output_count: 1,
            needs_table: true,
            ingredients: vec![("diamond".into(), 3), ("stick".into(), 2)],
        },
        Recipe {
            output: "iron_sword".into(),
            output_count: 1,
            needs_table: true,
            ingredients: vec![("iron_ingot".into(), 2), ("stick".into(), 1)],
        },
        Recipe {
            output: "diamond_sword".into(),
            output_count: 1,
            needs_table: true,
            ingredients: vec![("diamond".into(), 2), ("stick".into(), 1)],
        },
    ]
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CraftStep {
    pub item: String,
    pub crafts: u32,
    pub produces: u32,
    pub needs_table: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CraftPlan {
    pub steps: Vec<CraftStep>,
    pub missing: HashMap<String, u32>,
    pub needs_table: bool,
}

impl CraftPlan {
    pub fn feasible(&self) -> bool {
        self.missing.is_empty()
    }
}

/// Plan the ordered crafting steps needed to obtain `amount` of `target`,
/// consuming items from a simulated copy of `have`.
pub fn plan_craft(
    recipes: &[Recipe],
    have: &HashMap<String, u32>,
    target: &str,
    amount: u32,
) -> CraftPlan {
    let mut stock = have.clone();
    let mut steps = Vec::new();
    let mut missing = HashMap::new();
    let mut needs_table = false;
    let target_norm = target.strip_prefix("minecraft:").unwrap_or(target);

    fn resolve(
        recipes: &[Recipe],
        stock: &mut HashMap<String, u32>,
        steps: &mut Vec<CraftStep>,
        missing: &mut HashMap<String, u32>,
        needs_table: &mut bool,
        item: &str,
        need: u32,
        depth: u32,
    ) {
        if need == 0 || depth > 8 {
            return;
        }
        let avail = stock.get(item).copied().unwrap_or(0);
        if avail >= need {
            *stock.entry(item.to_string()).or_insert(0) -= need;
            return;
        }
        let deficit = need - avail;
        stock.insert(item.to_string(), 0);

        let Some(recipe) = recipes.iter().find(|r| r.output == item) else {
            *missing.entry(item.to_string()).or_insert(0) += deficit;
            return;
        };
        let crafts = deficit.div_ceil(recipe.output_count);
        for (ing, per) in &recipe.ingredients {
            resolve(
                recipes,
                stock,
                steps,
                missing,
                needs_table,
                ing,
                per * crafts,
                depth + 1,
            );
        }
        if recipe.needs_table {
            *needs_table = true;
        }
        let produces = crafts * recipe.output_count;
        let leftover = produces.saturating_sub(deficit);
        if leftover > 0 {
            *stock.entry(item.to_string()).or_insert(0) += leftover;
        }
        steps.push(CraftStep {
            item: item.to_string(),
            crafts,
            produces,
            needs_table: recipe.needs_table,
        });
    }

    resolve(
        recipes,
        &mut stock,
        &mut steps,
        &mut missing,
        &mut needs_table,
        target_norm,
        amount,
        0,
    );

    CraftPlan {
        steps,
        missing,
        needs_table,
    }
}

/// One villager trade offer (`dev.westside.Westside`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MerchantOffer {
    pub index: usize,
    pub cost_a: String,
    pub cost_a_count: u32,
    pub cost_b: Option<(String, u32)>,
    pub result: String,
    pub result_count: u32,
    pub uses: u32,
    pub max_uses: u32,
    pub disabled: bool,
}

impl MerchantOffer {
    pub fn available(&self) -> bool {
        !self.disabled && self.uses < self.max_uses
    }

    pub fn affordable_with(&self, stock: &HashMap<String, u32>) -> bool {
        if !self.available() {
            return false;
        }
        if stock.get(&self.cost_a).copied().unwrap_or(0) < self.cost_a_count {
            return false;
        }
        if let Some((ref item, count)) = self.cost_b {
            if stock.get(item).copied().unwrap_or(0) < count {
                return false;
            }
        }
        true
    }
}

/// Ledger of completed villager trades (`dev.westside.own.Ledger`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TradeLedger {
    pub trades: HashMap<String, u64>,
}

impl TradeLedger {
    pub fn record(&mut self, result_item: &str, count: u32) {
        *self.trades.entry(result_item.to_string()).or_insert(0) += u64::from(count);
    }

    pub fn total_for(&self, item: &str) -> u64 {
        self.trades.get(item).copied().unwrap_or(0)
    }

    /// Pick the best affordable offer that produces `want_item` (cheapest `cost_a_count` per output).
    pub fn pick_offer<'a>(
        offers: &'a [MerchantOffer],
        want_item: &str,
        stock: &HashMap<String, u32>,
    ) -> Option<&'a MerchantOffer> {
        let want_norm = want_item.strip_prefix("minecraft:").unwrap_or(want_item);
        offers
            .iter()
            .filter(|o| {
                let res = o.result.strip_prefix("minecraft:").unwrap_or(&o.result);
                res == want_norm && o.affordable_with(stock)
            })
            .min_by_key(|o| o.cost_a_count * 100 / o.result_count.max(1))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plans_diamond_pickaxe_from_logs_and_diamonds() {
        let recipes = builtin_recipes();
        let mut have = HashMap::new();
        have.insert("oak_log".into(), 1);
        have.insert("diamond".into(), 3);

        let plan = plan_craft(&recipes, &have, "diamond_pickaxe", 1);
        assert!(plan.feasible());
        assert!(plan.needs_table);
        assert!(plan.steps.iter().any(|s| s.item == "oak_planks"));
        assert!(plan.steps.iter().any(|s| s.item == "stick"));
        assert_eq!(plan.steps.last().unwrap().item, "diamond_pickaxe");
    }

    #[test]
    fn reports_missing_materials() {
        let recipes = builtin_recipes();
        let mut have = HashMap::new();
        have.insert("stick".into(), 2);
        let plan = plan_craft(&recipes, &have, "iron_pickaxe", 1);
        assert!(!plan.feasible());
        assert_eq!(plan.missing.get("iron_ingot"), Some(&3));
    }

    #[test]
    fn trade_ledger_picks_cheapest_affordable_offer() {
        let offers = vec![
            MerchantOffer {
                index: 0,
                cost_a: "emerald".into(),
                cost_a_count: 5,
                cost_b: None,
                result: "iron_pickaxe".into(),
                result_count: 1,
                uses: 0,
                max_uses: 12,
                disabled: false,
            },
            MerchantOffer {
                index: 1,
                cost_a: "emerald".into(),
                cost_a_count: 3,
                cost_b: None,
                result: "iron_pickaxe".into(),
                result_count: 1,
                uses: 0,
                max_uses: 12,
                disabled: false,
            },
        ];
        let mut stock = HashMap::new();
        stock.insert("emerald".into(), 4);
        let best = TradeLedger::pick_offer(&offers, "iron_pickaxe", &stock).unwrap();
        assert_eq!(best.index, 1);

        let mut ledger = TradeLedger::default();
        ledger.record(&best.result, best.result_count);
        assert_eq!(ledger.total_for("iron_pickaxe"), 1);
    }
}
