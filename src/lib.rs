//! 真实掉落 (Realistic Drops) - NCLR Horizon wasm mod.
//!
//! 1. 掉落物平躺地面渲染：覆盖 `minecraft:item` 实体渲染器，去掉原版旋转与上下浮动，物品贴面朝上平躺。
//! 2. 关闭自动拾取：`item_picked_up` 一律禁止行走触碰拾取。
//! 3. 右键手动拾取：瞄准 3.5 格内的掉落物右键拾取（潜行右键拾取附近同种掉落物）；
//!    空手右键空气由客户端发 `realisticdrops:pickup` 负载通知服务端。
//! 4. 疾跑投掷更远：疾跑玩家丢出的物品在进入世界时放大水平初速度。
//! 5. 水面漂浮：保留原版物品实体浮力，不做改动。

use std::sync::{Arc, Mutex};

use mod_api::{
    BlockEntityDrawContext, ClientHost, EntityJoinLevelEvent, EntityRef, EntityRenderer,
    EntityRenderState, Flow, Hand, Hooks, Host, HostSide, IPayloadContext, InteractionResult,
    ItemDisplayContext, ItemKey, ItemPickedUpEvent, ItemStack, PayloadCodec, PayloadId, PlayerRef,
    RegisterEntityRenderersEvent, Registrar, RegistrationContext, RightClickBlockEvent,
    RightClickEmptyEvent, RightClickItemEvent, ServerHost, ToServer, TriState, VarInt,
};

const ITEM_ENTITY_ID: &str = "minecraft:item";
const PICKUP_CHANNEL: &str = "realisticdrops:pickup";

/// 手动拾取判定距离（格，自眼睛到掉落物中心）。
const PICKUP_REACH: f64 = 3.5;
/// 准星容差半径（格）：射线到掉落物中心的垂直距离上限。
const PICKUP_AIM_RADIUS: f64 = 0.45;
/// 掉落物实体包围盒中心相对脚底位置的抬高（原版物品实体高 0.25 格）。
const ITEM_CENTER_LIFT: f64 = 0.125;
/// 疾跑投掷水平初速度倍率。
const SPRINT_THROW_MULTIPLIER: f64 = 1.8;
/// 疾跑投掷额外上抛速度（格/刻）。
const SPRINT_THROW_LIFT: f64 = 0.08;

/// 平躺渲染时每份物品相对实体中心的 Y 偏移（格），使其贴地而不悬空。
const FLAT_REST_Y: f32 = 0.04;
/// 数量大于 1 时最多渲染的平放份数。
const FLAT_MAX_COPIES: u32 = 3;
/// 多份物品第二、三份相对中心的散开半径（格）。
const FLAT_SCATTER_RADIUS: f32 = 0.075;

/// 客户端发往服务端的手动拾取请求：被点击的掉落物实体网络 ID。
#[derive(PayloadCodec)]
struct PickupRequest {
    entity: VarInt,
}

static PICKUP_TOKEN: Mutex<Option<ToServer<PickupRequest>>> = Mutex::new(None);

#[derive(Default)]
struct RealisticDropsMod;

/// 掉落物平躺渲染器：覆盖原版 `minecraft:item` 渲染（原版为竖立、旋转并上下浮动）。
struct FlatItemRenderer;

impl EntityRenderer for FlatItemRenderer {
    fn submit(
        &self,
        entity: &EntityRenderState,
        draw: &mut dyn BlockEntityDrawContext,
    ) -> Result<(), String> {
        let Some(item) = entity.item.as_ref() else {
            return Ok(());
        };
        let Some(stack) = item.stack.as_ref() else {
            return Ok(());
        };
        if stack.count() == 0 {
            return Ok(());
        }
        // 每个实体一个固定朝向（0..360 度），数量大于 1 时散开成小堆。
        let base_yaw = (entity.id.wrapping_mul(2_654_435_761) % 360) as f32;
        let copies = stack.count().min(FLAT_MAX_COPIES);
        for copy in 0..copies {
            let angle_deg = base_yaw + copy as f32 * 57.0;
            let angle = angle_deg.to_radians();
            let (ox, oz) = if copy == 0 {
                (0.0, 0.0)
            } else {
                (
                    angle.cos() * FLAT_SCATTER_RADIUS,
                    angle.sin() * FLAT_SCATTER_RADIUS,
                )
            };
            let seed = (entity.id as i32)
                .wrapping_mul(31)
                .wrapping_add(copy as i32);
            draw.push();
            // 先摆到散开位置并绕 Y 轴转出随机朝向。
            draw.translate([ox, 0.0, oz]);
            draw.rotate_about([0.0, 1.0, 0.0], angle_deg, [0.0, 0.0, 0.0]);
            // Ground 展示变换（horizon-assets item_transform_matrix：T(t)·S(0.5)·T(-0.5,-0.5,-0.5)，t=(0,0.125,0)）
            // 先把模型中心从 (0.5,0.5,0.5) 归到原点再缩放，因此变换后模型中心在 (0, 0.125, 0)；
            // 绕 X 轴 -90 度后中心变为 (0, 0, -0.125)，此处平移回 (0, FLAT_REST_Y, 0)。
            draw.translate([0.0, FLAT_REST_Y, 0.125]);
            draw.rotate_about([1.0, 0.0, 0.0], -90.0, [0.0, 0.0, 0.0]);
            draw.item(stack, ItemDisplayContext::Ground, None, seed);
            draw.pop();
        }
        Ok(())
    }
}

impl RealisticDropsMod {
    fn register_payload(registrar: &mut dyn Registrar) {
        let token = registrar
            .payload_handlers()
            .registrar("1")
            .play_to_server_typed::<PickupRequest>(
                PayloadId(PICKUP_CHANNEL.to_string()),
                on_pickup_request,
            );
        *PICKUP_TOKEN.lock().unwrap_or_else(|error| error.into_inner()) = Some(token);
    }

    fn send_pickup(host: &mut dyn ClientHost, entity_id: u32) {
        let Ok(id) = i32::try_from(entity_id) else {
            return;
        };
        let guard = PICKUP_TOKEN.lock().unwrap_or_else(|error| error.into_inner());
        let Some(token) = guard.as_ref() else {
            return;
        };
        drop(token.send(host, &PickupRequest { entity: VarInt(id) }));
    }
}

#[mod_api::horizon_mod]
impl Hooks for RealisticDropsMod {
    fn register(&self, registrar: &mut dyn Registrar, _context: &RegistrationContext) {
        Self::register_payload(registrar);
    }

    fn register_entity_renderers(
        &self,
        _context: &RegistrationContext,
        event: &mut RegisterEntityRenderersEvent<'_>,
    ) {
        event
            .renderers
            .register(ITEM_ENTITY_ID.to_string(), Arc::new(FlatItemRenderer));
    }

    /// 禁止原版自动拾取：玩家走过掉落物不再自动收入背包，只能右键手动拾取。
    fn item_picked_up(&self, _host: &mut dyn ServerHost, event: &mut ItemPickedUpEvent<'_>) {
        *event.can_pickup = TriState::False;
    }

    /// 疾跑投掷更远：玩家丢出的物品进入世界时放大水平初速度。
    fn entity_join_level(
        &self,
        host: &mut dyn ServerHost,
        event: &mut EntityJoinLevelEvent<'_>,
    ) -> Flow {
        if event.loaded_from_disk || event.kind != ITEM_ENTITY_ID {
            return Flow::Continue;
        }
        let Some(entity) = host.entity(event.entity) else {
            return Flow::Continue;
        };
        let Some(item) = host.item_entity(entity) else {
            return Flow::Continue;
        };
        let Some(owner) = item.owner(host) else {
            return Flow::Continue;
        };
        if owner.is_sprinting(host) != Some(true) {
            return Flow::Continue;
        }
        let Some(velocity) = entity.velocity(host) else {
            return Flow::Continue;
        };
        let boosted = [
            velocity[0] * SPRINT_THROW_MULTIPLIER,
            velocity[1] + SPRINT_THROW_LIFT,
            velocity[2] * SPRINT_THROW_MULTIPLIER,
        ];
        entity.set_velocity(host, boosted);
        Flow::Continue
    }

    /// 右键对着方块瞄准掉落物：拦截方块放置，改为拾取。
    fn right_click_block(&self, host: HostSide, event: &mut RightClickBlockEvent<'_>) -> Flow {
        match host {
            HostSide::Server(host) => {
                let Some(player) = host.player(event.click.player) else {
                    return Flow::Continue;
                };
                if pickup_aimed(host, player) {
                    *event.cancellation_result = InteractionResult::Success;
                    Flow::Cancel
                } else {
                    Flow::Continue
                }
            }
            HostSide::Client(host) => {
                let Some(player) = host.local_player() else {
                    return Flow::Continue;
                };
                if aimed_item(host, player).is_some() {
                    *event.cancellation_result = InteractionResult::Success;
                    Flow::Cancel
                } else {
                    Flow::Continue
                }
            }
        }
    }

    /// 右键对着空气（手持物品）：瞄准掉落物时拦截物品使用，改为拾取。
    fn right_click_item(&self, host: HostSide, event: &mut RightClickItemEvent<'_>) -> Flow {
        match host {
            HostSide::Server(host) => {
                let Some(player) = host.player(event.click.player) else {
                    return Flow::Continue;
                };
                if pickup_aimed(host, player) {
                    *event.cancellation_result = InteractionResult::Success;
                    Flow::Cancel
                } else {
                    Flow::Continue
                }
            }
            HostSide::Client(host) => {
                let Some(player) = host.local_player() else {
                    return Flow::Continue;
                };
                if aimed_item(host, player).is_some() {
                    *event.cancellation_result = InteractionResult::Success;
                    Flow::Cancel
                } else {
                    Flow::Continue
                }
            }
        }
    }

    /// 空手右键空气：原版客户端不发包，客户端找到准星瞄准的掉落物后发负载通知服务端拾取。
    fn right_click_empty(&self, host: &mut dyn ClientHost, event: &mut RightClickEmptyEvent) {
        if event.hand != Hand::Main {
            return;
        }
        let Some(player) = host.local_player() else {
            return;
        };
        let Some(target) = aimed_item(host, player) else {
            return;
        };
        Self::send_pickup(host, target.id());
    }
}

fn on_pickup_request(value: PickupRequest, context: &mut dyn IPayloadContext) -> Result<(), String> {
    let player = context
        .player()
        .map_err(|error| format!("no player: {error:?}"))?;
    let host = context
        .server_host()
        .map_err(|error| format!("no server host: {error:?}"))?;
    let Ok(entity_id) = u32::try_from(value.entity.0) else {
        return Ok(());
    };
    pickup_entity(host, player, entity_id);
    Ok(())
}

fn is_item_entity(host: &dyn Host, entity: EntityRef) -> bool {
    entity
        .kind(host)
        .is_some_and(|kind| kind.id(host) == ITEM_ENTITY_ID)
}

fn item_center(host: &dyn Host, entity: EntityRef) -> Option<[f64; 3]> {
    entity.position(host).map(|pos| {
        [
            pos[0],
            pos[1] + ITEM_CENTER_LIFT,
            pos[2],
        ]
    })
}

fn look_vector(rotation: [f32; 2]) -> [f64; 3] {
    let yaw = f64::from(rotation[0]).to_radians();
    let pitch = f64::from(rotation[1]).to_radians();
    let cos_pitch = pitch.cos();
    [
        -yaw.sin() * cos_pitch,
        -pitch.sin(),
        yaw.cos() * cos_pitch,
    ]
}

/// 返回 (到准星射线的垂直距离平方, 沿射线距离)；不在拾取距离或容差内返回 None。
fn ray_score(eye: [f64; 3], direction: [f64; 3], point: [f64; 3]) -> Option<(f64, f64)> {
    let to = [
        point[0] - eye[0],
        point[1] - eye[1],
        point[2] - eye[2],
    ];
    let along = to[0] * direction[0] + to[1] * direction[1] + to[2] * direction[2];
    if along <= 0.0 || along > PICKUP_REACH {
        return None;
    }
    let length_sq = to[0] * to[0] + to[1] * to[1] + to[2] * to[2];
    let perp_sq = length_sq - along * along;
    if perp_sq > PICKUP_AIM_RADIUS * PICKUP_AIM_RADIUS {
        return None;
    }
    Some((perp_sq, along))
}

/// 收集玩家眼睛周围拾取距离内的全部掉落物实体（客户端与服务端共用）。
fn items_near(
    host: &dyn Host,
    player: PlayerRef,
) -> Option<([f64; 3], [f64; 3], Vec<EntityRef>)> {
    let entity = player.entity();
    let eye = entity.eye_position(host)?;
    let rotation = entity.rotation(host)?;
    let level = player.level(host)?;
    let bound = PICKUP_REACH + 0.5;
    let found = level.entities_in(
        host,
        [eye[0] - bound, eye[1] - bound, eye[2] - bound],
        [eye[0] + bound, eye[1] + bound, eye[2] + bound],
    )?;
    let items = found
        .into_iter()
        .filter(|entity| is_item_entity(host, *entity))
        .collect();
    Some((eye, look_vector(rotation), items))
}

/// 准星瞄准的掉落物实体（客户端与服务端共用，不读取服务端专属的物品堆内容）。
fn aimed_item(host: &dyn Host, player: PlayerRef) -> Option<EntityRef> {
    let (eye, direction, items) = items_near(host, player)?;
    let mut best: Option<(f64, f64, EntityRef)> = None;
    for entity in items {
        let Some(center) = item_center(host, entity) else {
            continue;
        };
        let Some((perp_sq, along)) = ray_score(eye, direction, center) else {
            continue;
        };
        let better = match best {
            None => true,
            Some((best_perp, best_along, _)) => {
                perp_sq < best_perp || (perp_sq == best_perp && along < best_along)
            }
        };
        if better {
            best = Some((perp_sq, along, entity));
        }
    }
    best.map(|(_, _, entity)| entity)
}

/// 服务端：拾取准星瞄准的掉落物；潜行时改为拾取附近同种掉落物。
fn pickup_aimed(host: &mut dyn ServerHost, player: PlayerRef) -> bool {
    let Some((eye, _, _)) = items_near(host, player) else {
        return false;
    };
    let Some(target_entity) = aimed_item(host, player) else {
        return false;
    };
    let Some(target) = host.item_entity(target_entity) else {
        return false;
    };
    let Some(stack) = target.stack(host) else {
        return false;
    };
    if player.entity().pose(host) == Some("crouching") {
        return pickup_near_kind(host, player, eye, stack.item());
    }
    give_and_discard(host, player, target_entity, stack)
}

/// 服务端：按客户端负载给出的实体 ID 拾取（校验距离与潜行规则）。
fn pickup_entity(host: &mut dyn ServerHost, player: PlayerRef, entity_id: u32) -> bool {
    let Some(entity) = host.entity(entity_id) else {
        return false;
    };
    if !is_item_entity(host, entity) {
        return false;
    }
    let Some(eye) = player.entity().eye_position(host) else {
        return false;
    };
    let Some(center) = item_center(host, entity) else {
        return false;
    };
    let dx = center[0] - eye[0];
    let dy = center[1] - eye[1];
    let dz = center[2] - eye[2];
    if dx * dx + dy * dy + dz * dz > PICKUP_REACH * PICKUP_REACH {
        return false;
    }
    let Some(item) = host.item_entity(entity) else {
        return false;
    };
    let Some(stack) = item.stack(host) else {
        return false;
    };
    if player.entity().pose(host) == Some("crouching") {
        return pickup_near_kind(host, player, eye, stack.item());
    }
    give_and_discard(host, player, entity, stack)
}

/// 服务端：拾取玩家周围 3.5 格内所有同种物品。
fn pickup_near_kind(
    host: &mut dyn ServerHost,
    player: PlayerRef,
    eye: [f64; 3],
    kind: ItemKey,
) -> bool {
    let Some(level) = player.level(host) else {
        return false;
    };
    let found = level.entities_in(
        host,
        [
            eye[0] - PICKUP_REACH,
            eye[1] - PICKUP_REACH,
            eye[2] - PICKUP_REACH,
        ],
        [
            eye[0] + PICKUP_REACH,
            eye[1] + PICKUP_REACH,
            eye[2] + PICKUP_REACH,
        ],
    );
    let Some(found) = found else {
        return false;
    };
    let mut picked = false;
    for entity in found {
        if !is_item_entity(host, entity) {
            continue;
        }
        let Some(center) = item_center(host, entity) else {
            continue;
        };
        let dx = center[0] - eye[0];
        let dy = center[1] - eye[1];
        let dz = center[2] - eye[2];
        if dx * dx + dy * dy + dz * dz > PICKUP_REACH * PICKUP_REACH {
            continue;
        }
        let Some(item) = host.item_entity(entity) else {
            continue;
        };
        let Some(stack) = item.stack(host) else {
            continue;
        };
        if stack.item() != kind {
            continue;
        }
        if give_and_discard(host, player, entity, stack) {
            picked = true;
        }
    }
    picked
}

/// 服务端：把物品堆放进玩家背包，成功后移除该掉落物实体。
fn give_and_discard(
    host: &mut dyn ServerHost,
    player: PlayerRef,
    entity: EntityRef,
    stack: ItemStack,
) -> bool {
    if player.give_stack(host, stack).is_err() {
        return false;
    }
    entity.discard(host)
}