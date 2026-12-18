//! Ability lifetime, protected demon targets, and automatic Storyteller decisions.

mod common;

use botc_mcp::auth::Token;
use botc_mcp::comms::PublicEvent;
use botc_mcp::game::{
    Game, HostDecision, NightActionPayload, NightStep, PendingHostDecision, Phase, RoleAssignment,
    SeatId, StChoiceMode, StartOpts,
};
use botc_mcp::roles::Character;

fn scripted_day1(roles: &[Character], mode: StChoiceMode) -> (Game, Token, Vec<Token>) {
    let lobby = Game::create_with_salt(common::names(roles.len()), 42, 0).unwrap();
    let mut game = lobby.game;
    game.start_game(
        &lobby.host_token,
        StartOpts {
            assignments: Some(
                roles
                    .iter()
                    .enumerate()
                    .map(|(id, role)| RoleAssignment::normal(SeatId(id as u8), *role))
                    .collect(),
            ),
            st_choice_mode: mode,
            ..Default::default()
        },
    )
    .unwrap();
    common::to_day1(&mut game, &lobby.host_token);
    (game, lobby.host_token, lobby.player_tokens)
}

#[test]
fn demon_victims_skip_later_night_wakes_and_results() {
    use Character::*;
    let roles = [
        Imp,
        Baron,
        Soldier,
        Undertaker,
        Empath,
        FortuneTeller,
        Butler,
    ];
    for mode in [StChoiceMode::HostFirst, StChoiceMode::Random] {
        for target in [SeatId(3), SeatId(4), SeatId(5), SeatId(6)] {
            let (mut game, host, tokens) = scripted_day1(&roles, mode);
            botc_mcp::game::resolve_execution(&mut game, SeatId(2));
            let messages_before = game.private_inboxes.since(target, 0).len();
            let master_before = game.seats[target.0 as usize].butler_master;

            game.enter_night(2).unwrap();
            assert!(matches!(
                game.pending_night.as_ref().map(|p| p.step),
                Some(NightStep::DemonKill { seat: SeatId(0) })
            ));
            game.night_action(&tokens[0], NightActionPayload::PickOne { target })
                .unwrap();

            while game.pending_night.is_some() || game.pending_host.is_some() {
                assert!(game.pending_night.as_ref().is_none_or(|p| p.seat != target));
                assert!(!matches!(
                    game.pending_host.as_ref(),
                    Some(PendingHostDecision::NightInfo { seat, .. }) if *seat == target
                ));
                game.skip_night_action(&host).unwrap();
            }
            assert!(matches!(game.phase, Phase::Day { day: 2, .. }));
            assert!(!game.seats[target.0 as usize].alive);
            assert_eq!(game.private_inboxes.since(target, 0).len(), messages_before);
            assert_eq!(game.seats[target.0 as usize].butler_master, master_before);
        }
    }
}

#[test]
fn monk_protection_prevents_starpass_and_mayor_redirect() {
    use Character::*;
    let roles = [Imp, Monk, Mayor, Baron, Soldier];
    for mode in [StChoiceMode::HostFirst, StChoiceMode::Random] {
        for (target, living_minion) in [(SeatId(0), true), (SeatId(0), false), (SeatId(2), true)] {
            let (mut game, _, tokens) = scripted_day1(&roles, mode);
            if !living_minion {
                botc_mcp::game::resolve_execution(&mut game, SeatId(3));
            }
            game.enter_night(2).unwrap();
            game.night_action(&tokens[1], NightActionPayload::PickOne { target })
                .unwrap();
            game.night_action(&tokens[0], NightActionPayload::PickOne { target })
                .unwrap();

            assert!(game.seats[target.0 as usize].alive);
            assert_eq!(game.seats[3].true_character, Some(Baron));
            assert!(game.pending_host.is_none());
            assert!(game.winner.is_none());
            assert!(matches!(game.phase, Phase::Day { day: 2, .. }));
        }
    }
}

#[test]
fn random_mayor_decision_applies_the_host_skip_default() {
    use Character::*;
    let roles = [Imp, Baron, Mayor, Soldier, Empath];
    let (mut game, _, tokens) = scripted_day1(&roles, StChoiceMode::Random);
    game.enter_night(2).unwrap();
    game.night_action(
        &tokens[0],
        NightActionPayload::PickOne { target: SeatId(2) },
    )
    .unwrap();

    assert!(game.pending_host.is_none());
    assert!(game.seats.iter().all(|seat| seat.alive));
    assert!(matches!(game.phase, Phase::Day { day: 2, .. }));
}

#[test]
fn random_starpass_matches_seeded_host_skip_and_advances_night() {
    use Character::*;
    let roles = [Imp, Baron, Spy, Soldier, Empath];
    let mut chosen = Vec::new();
    for mode in [StChoiceMode::HostFirst, StChoiceMode::Random] {
        let (mut game, host, tokens) = scripted_day1(&roles, mode);
        game.enter_night(2).unwrap();
        common::advance_to_imp_kill(&mut game, &host, &tokens, SeatId(3), None);
        game.night_action(
            &tokens[0],
            NightActionPayload::PickOne { target: SeatId(0) },
        )
        .unwrap();

        if mode == StChoiceMode::HostFirst {
            assert!(matches!(
                game.pending_host,
                Some(PendingHostDecision::StarpassPick { .. })
            ));
            assert!(game.seats[0].alive);
            common::finish_night(&mut game, &host);
        }
        assert!(game.pending_host.is_none());
        assert!(!game.seats[0].alive);
        assert!(matches!(game.phase, Phase::Day { day: 2, .. }));
        let new_imp = game
            .seats
            .iter()
            .find(|s| s.alive && s.true_character == Some(Imp))
            .unwrap()
            .id;
        assert!([SeatId(1), SeatId(2)].contains(&new_imp));
        chosen.push(new_imp);
    }
    assert_eq!(chosen[0], chosen[1]);
}

#[test]
fn eligible_scarlet_woman_must_receive_starpass() {
    use Character::*;
    let roles = [Imp, Baron, ScarletWoman, Soldier, Empath];
    for mode in [StChoiceMode::HostFirst, StChoiceMode::Random] {
        let (mut game, host, tokens) = scripted_day1(&roles, mode);
        game.enter_night(2).unwrap();
        game.night_action(
            &tokens[0],
            NightActionPayload::PickOne { target: SeatId(0) },
        )
        .unwrap();
        if mode == StChoiceMode::HostFirst {
            assert!(matches!(
                game.pending_host.as_ref(),
                Some(PendingHostDecision::StarpassPick { minions, .. }) if minions == &[SeatId(2)]
            ));
            assert!(game
                .host_decide(&host, HostDecision::StarpassPick { minion: SeatId(1) })
                .is_err());
            common::finish_night(&mut game, &host);
        }
        assert!(!game.seats[0].alive);
        assert_eq!(game.seats[1].true_character, Some(Baron));
        assert_eq!(game.seats[2].true_character, Some(Imp));
        assert!(game.pending_host.is_none());
    }
}

#[test]
fn ineligible_scarlet_woman_does_not_force_starpass() {
    use Character::*;
    let roles = [Imp, Baron, ScarletWoman, Soldier, Empath];
    for disabled in [true, false] {
        let (mut game, host, tokens) = scripted_day1(&roles, StChoiceMode::HostFirst);
        if disabled {
            game.seats[2].poisoned = true;
        } else {
            botc_mcp::game::resolve_execution(&mut game, SeatId(3));
        }
        game.enter_night(2).unwrap();
        game.night_action(
            &tokens[0],
            NightActionPayload::PickOne { target: SeatId(0) },
        )
        .unwrap();
        assert!(matches!(
            game.pending_host.as_ref(),
            Some(PendingHostDecision::StarpassPick { minions, .. }) if minions == &[SeatId(1), SeatId(2)]
        ));
        game.host_decide(&host, HostDecision::StarpassPick { minion: SeatId(1) })
            .unwrap();
        assert_eq!(game.seats[1].true_character, Some(Imp));
        assert_eq!(game.seats[2].true_character, Some(ScarletWoman));
    }
}

#[test]
fn slaying_the_nominee_before_execution_does_not_kill_twice() {
    use Character::*;
    let roles = [Imp, ScarletWoman, Slayer, Undertaker, Mayor, Soldier];
    let (mut game, host, tokens) = scripted_day1(&roles, StChoiceMode::HostFirst);
    game.nominate(SeatId(5), SeatId(0)).unwrap();
    common::all_vote(&mut game, &tokens, SeatId(0), true);
    game.day_action_slay(SeatId(2), SeatId(0)).unwrap();
    assert!(!game.seats[0].alive);
    assert_eq!(game.seats[1].true_character, Some(Imp));
    game.seats[0].ghost_vote_available = false;

    game.end_nominations(&host).unwrap();
    assert!(game.executed_today.is_none());
    assert!(!game.seats[0].ghost_vote_available);
    assert!(game.winner.is_none());
    assert!(!game
        .night_queue
        .contains(&NightStep::Undertaker { seat: SeatId(3) }));
    let events = game.public_log.since(0);
    assert_eq!(
        events
            .iter()
            .filter(|(_, event)| matches!(event, PublicEvent::PlayerDied { seat: SeatId(0) }))
            .count(),
        1
    );
    assert!(events
        .iter()
        .any(|(_, event)| matches!(event, PublicEvent::Executed { seat: SeatId(0) })));
    assert!(matches!(
        game.pending_night.as_ref().map(|p| p.step),
        Some(NightStep::DemonKill { seat: SeatId(1) })
    ));
}
